fn main() {
    println!("cargo:rustc-check-cfg=cfg(midulive_vaapi)");
    println!("cargo:rerun-if-changed=src/vaapi_ffmpeg.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let probe = |name| pkg_config::Config::new().cargo_metadata(false).probe(name);
    let (Ok(codec), Ok(util)) = (probe("libavcodec"), probe("libavutil")) else {
        return;
    };
    // Se enlaza al ABI de los headers presentes en el sistema de build.
    cc::Build::new()
        .file("src/vaapi_ffmpeg.c")
        .includes(&codec.include_paths)
        .includes(&util.include_paths)
        .compile("midulive_vaapi");
    for library in [codec, util] {
        for path in library.link_paths {
            println!("cargo:rustc-link-search=native={}", path.display());
        }
        for name in library.libs {
            println!("cargo:rustc-link-lib={name}");
        }
    }
    println!("cargo:rustc-cfg=midulive_vaapi");
}
