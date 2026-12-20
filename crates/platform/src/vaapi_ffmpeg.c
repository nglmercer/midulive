// Adaptador NV12 → VA-API. Los objetos de FFmpeg no cruzan el límite con Rust.
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavcodec/bsf.h>
#include <libavutil/hwcontext.h>
#include <libavutil/opt.h>

// FFmpeg 6 usaba FF_PROFILE_*; mantener la compatibilidad con sus headers.
#ifndef AV_PROFILE_H264_MAIN
#define AV_PROFILE_H264_CONSTRAINED_BASELINE FF_PROFILE_H264_CONSTRAINED_BASELINE
#define AV_PROFILE_H264_MAIN FF_PROFILE_H264_MAIN
#define AV_PROFILE_H264_HIGH FF_PROFILE_H264_HIGH
#define AV_PROFILE_HEVC_MAIN FF_PROFILE_HEVC_MAIN
#endif

typedef struct {
    uint32_t width, height, fps, kbps, gop;
    int32_t codec, profile, abr;
} MiduliveVaParams;

typedef struct {
    const uint8_t *data;
    size_t len;
    int64_t pts;
    int32_t keyframe;
} MiduliveVaPacket;

typedef struct {
    AVCodecContext *codec;
    AVFrame *nv12;
    AVFrame *surface;
    AVPacket *packet;
} MiduliveVaEncoder;

void midulive_va_close(MiduliveVaEncoder *encoder) {
    if (!encoder)
        return;
    av_packet_free(&encoder->packet);
    av_frame_free(&encoder->surface);
    av_frame_free(&encoder->nv12);
    avcodec_free_context(&encoder->codec);
    free(encoder);
}

int midulive_va_open(const char *path, const MiduliveVaParams *params, MiduliveVaEncoder **out) {
    const AVCodec *codec = avcodec_find_encoder_by_name(params->codec ? "hevc_vaapi" : "h264_vaapi");
    if (!codec)
        return AVERROR_ENCODER_NOT_FOUND;

    MiduliveVaEncoder *encoder = calloc(1, sizeof(*encoder));
    if (!encoder)
        return AVERROR(ENOMEM);

    AVBufferRef *device = NULL;
    int rc = av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_VAAPI, path, NULL, 0);
    if (rc < 0)
        goto fail;

    encoder->codec = avcodec_alloc_context3(codec);
    encoder->nv12 = av_frame_alloc();
    encoder->surface = av_frame_alloc();
    encoder->packet = av_packet_alloc();
    if (!encoder->codec || !encoder->nv12 || !encoder->surface || !encoder->packet) {
        rc = AVERROR(ENOMEM);
        goto fail;
    }

    AVCodecContext *ctx = encoder->codec;
    ctx->width = params->width;
    ctx->height = params->height;
    ctx->time_base = (AVRational){1, 1000};
    ctx->framerate = (AVRational){params->fps, 1};
    ctx->gop_size = params->gop;
    ctx->max_b_frames = 0;
    ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    ctx->bit_rate = (int64_t) params->kbps * 1000;
    ctx->rc_max_rate = ctx->bit_rate * (params->abr ? 2 : 1);
    ctx->rc_min_rate = params->abr ? 0 : ctx->bit_rate;
    ctx->rc_buffer_size = (int) ctx->rc_max_rate;
    ctx->color_range = AVCOL_RANGE_MPEG;
    ctx->colorspace = AVCOL_SPC_BT709;
    ctx->color_primaries = AVCOL_PRI_BT709;
    ctx->color_trc = AVCOL_TRC_BT709;
    if (params->codec) {
        ctx->profile = AV_PROFILE_HEVC_MAIN;
    } else {
        const int profiles[] = {AV_PROFILE_H264_CONSTRAINED_BASELINE, AV_PROFILE_H264_MAIN, AV_PROFILE_H264_HIGH};
        ctx->profile = profiles[params->profile];
    }

    ctx->hw_frames_ctx = av_hwframe_ctx_alloc(device);
    if (!ctx->hw_frames_ctx) {
        rc = AVERROR(ENOMEM);
        goto fail;
    }
    AVHWFramesContext *frames = (AVHWFramesContext *) ctx->hw_frames_ctx->data;
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = ctx->width;
    frames->height = ctx->height;
    // FFmpeg sólo tiene un envío pendiente por vez y recicla estas superficies.
    frames->initial_pool_size = 4;
    rc = av_hwframe_ctx_init(ctx->hw_frames_ctx);
    if (rc < 0)
        goto fail;

    rc = av_opt_set_int(ctx->priv_data, "async_depth", 1, 0);
    if (rc < 0)
        goto fail;
    rc = av_opt_set(ctx->priv_data, "rc_mode", params->abr ? "VBR" : "CBR", 0);
    if (rc < 0)
        goto fail;
    rc = avcodec_open2(ctx, codec, NULL);
    if (rc < 0)
        goto fail;

    encoder->nv12->format = AV_PIX_FMT_NV12;
    encoder->nv12->width = ctx->width;
    encoder->nv12->height = ctx->height;
    rc = av_frame_get_buffer(encoder->nv12, 32);
    if (rc < 0)
        goto fail;

    av_buffer_unref(&device);
    *out = encoder;
    return 0;

fail:
    av_buffer_unref(&device);
    midulive_va_close(encoder);
    return rc;
}

int midulive_va_send(MiduliveVaEncoder *encoder, const uint8_t *y, size_t y_stride,
                     const uint8_t *uv, size_t uv_stride, int64_t pts, int32_t keyframe) {
    AVFrame *nv12 = encoder->nv12;
    int rc = av_frame_make_writable(nv12);
    if (rc < 0)
        return rc;
    for (int row = 0; row < nv12->height; ++row)
        memcpy(nv12->data[0] + row * nv12->linesize[0], y + row * y_stride, nv12->width);
    for (int row = 0; row < nv12->height / 2; ++row)
        memcpy(nv12->data[1] + row * nv12->linesize[1], uv + row * uv_stride, nv12->width);

    AVFrame *surface = encoder->surface;
    rc = av_hwframe_get_buffer(encoder->codec->hw_frames_ctx, surface, 0);
    if (rc >= 0)
        rc = av_hwframe_transfer_data(surface, nv12, 0);
    if (rc >= 0) {
        surface->pts = pts;
        surface->pict_type = keyframe ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
        rc = avcodec_send_frame(encoder->codec, surface);
    }
    av_frame_unref(surface);
    return rc;
}

int midulive_va_flush(MiduliveVaEncoder *encoder) {
    int rc = avcodec_send_frame(encoder->codec, NULL);
    return rc == AVERROR_EOF ? 0 : rc;
}

static int is_aligned_dimension(int visible, int coded) {
    if (visible == coded)
        return 1;
    for (int block = 8; block <= 64; block *= 2)
        if (coded == FFALIGN(visible, block))
            return 1;
    return 0;
}

// Algunos drivers VA-API anuncian en el SPS el tamaño alineado (p. ej.
// 1920x1088 para 1080p) sin la ventana de conformidad. Sólo se inspeccionan
// los fotogramas clave HEVC, antes de extraer el hvcC para MP4 y RTMP.
static void fix_hevc_padding(AVPacket *packet, int width, int height) {
    AVCodecParserContext *parser = av_parser_init(AV_CODEC_ID_HEVC);
    if (!parser)
        return;
    AVCodecContext *ctx = avcodec_alloc_context3(NULL);
    AVBSFContext *filter = NULL;
    AVPacket *copy = NULL;
    if (!ctx)
        goto done;
    ctx->codec_id = AV_CODEC_ID_HEVC;
    parser->flags |= PARSER_FLAG_COMPLETE_FRAMES;
    uint8_t *data;
    int size;
    if (av_parser_parse2(parser, ctx, &data, &size, packet->data, packet->size,
                         packet->pts, packet->dts, packet->pos) < 0)
        goto done;

    // No sobrescribir recortes del driver ni ocultar un cambio de resolución.
    int right = parser->width - width;
    int bottom = parser->height - height;
    if ((!right && !bottom) ||
        parser->width != parser->coded_width || parser->height != parser->coded_height ||
        !is_aligned_dimension(width, parser->width) || !is_aligned_dimension(height, parser->height))
        goto done;

    const AVBitStreamFilter *bsf = av_bsf_get_by_name("hevc_metadata");
    if (!bsf || av_bsf_alloc(bsf, &filter) < 0)
        goto done;
    filter->par_in->codec_type = AVMEDIA_TYPE_VIDEO;
    filter->par_in->codec_id = AV_CODEC_ID_HEVC;
    filter->time_base_in = (AVRational){1, 1000};
    if (av_opt_set_int(filter->priv_data, "crop_right", right, 0) < 0 ||
        av_opt_set_int(filter->priv_data, "crop_bottom", bottom, 0) < 0 ||
        av_bsf_init(filter) < 0)
        goto done;

    // Si el filtro no está disponible o rechaza el SPS, conservar el original.
    copy = av_packet_clone(packet);
    if (copy && av_bsf_send_packet(filter, copy) == 0 &&
        av_bsf_receive_packet(filter, copy) == 0) {
        av_packet_unref(packet);
        av_packet_move_ref(packet, copy);
    }
done:
    av_packet_free(&copy);
    av_bsf_free(&filter);
    avcodec_free_context(&ctx);
    av_parser_close(parser);
}

int midulive_va_receive(MiduliveVaEncoder *encoder, MiduliveVaPacket *out) {
    AVPacket *packet = encoder->packet;
    av_packet_unref(packet);
    int rc = avcodec_receive_packet(encoder->codec, packet);
    if (rc == AVERROR(EAGAIN) || rc == AVERROR_EOF)
        return 0;
    if (rc < 0)
        return rc;
    if (encoder->codec->codec_id == AV_CODEC_ID_HEVC && (packet->flags & AV_PKT_FLAG_KEY))
        fix_hevc_padding(packet, encoder->codec->width, encoder->codec->height);
    out->data = packet->data;
    out->len = packet->size;
    out->pts = packet->pts;
    out->keyframe = !!(packet->flags & AV_PKT_FLAG_KEY);
    return 1;
}

void midulive_va_error(int error, char *message, size_t size) {
    av_strerror(error, message, size);
}
