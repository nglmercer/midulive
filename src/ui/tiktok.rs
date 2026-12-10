//! Sign-in and the lifetime of rooms owned by the primary TikTok destination.

use super::main_view::{MainView, on};
use super::palette;
use crate::config::Canvas;
use crate::i18n::tr;
use crate::tiktok::{self, Access, Account, Error, Info, Mode, PendingEnd, Stream};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) const LIVE_CENTER: &str = "https://livecenter.tiktok.com/live_monitor";
const PRODUCER: &str = "https://livecenter.tiktok.com/producer";

#[derive(Default)]
enum Login {
    #[default]
    Idle,
    Waiting {
        url: String,
        cancel: Arc<AtomicBool>,
    },
    Failed(&'static str),
}

#[derive(Default)]
pub(super) struct TikTok {
    login: Login,
    access: Option<Result<Info, Error>>,
    validation: u64,
    checking: bool,
    creating: Option<Creation>,
    active: Option<(u64, PendingEnd)>,
    ending: HashMap<PendingEnd, Arc<AtomicBool>>,
    uncertain: bool,
    shutting_down: bool,
}

struct Creation {
    dest: u64,
    cancelled: bool,
    add_to_live: bool,
    pending: Option<PendingEnd>,
}

/// A response that arrives after the app closed still gets a best-effort end.
/// After adoption, the persisted ledger owns the cleanup instead.
struct UnclaimedRoom {
    account: Account,
    stream: Option<Stream>,
}

impl Drop for UnclaimedRoom {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            let token = self.account.token.clone();
            network(move || {
                let _ = tiktok::end(&token, &stream.id);
            });
        }
    }
}

pub(super) fn network<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> async_channel::Receiver<T> {
    let (tx, rx) = async_channel::bounded(1);
    let _ = std::thread::Builder::new().name("tiktok-api".into()).spawn(move || {
        let _ = tx.send_blocking(job());
    });
    rx
}

impl TikTok {
    pub fn preparing(&self) -> bool {
        self.creating.is_some()
    }

    pub fn closing_rooms(&self) -> Vec<Arc<AtomicBool>> {
        self.ending.values().cloned().collect()
    }

    fn can_change_connection(&self, streaming: bool) -> bool {
        !streaming && !self.preparing() && !self.shutting_down
    }

    fn access(&self) -> Access {
        match &self.access {
            Some(Ok(info)) => info.access(),
            Some(Err(Error::Auth)) => Access::Reconnect,
            Some(Err(Error::Forbidden)) => Access::Denied,
            _ => Access::Unknown,
        }
    }
}

impl MainView {
    fn begin_tiktok_login(&mut self, cx: &mut Context<Self>) {
        if !self.tiktok.can_change_connection(self.engine.is_streaming()) || matches!(self.tiktok.login, Login::Waiting { .. })
        {
            return;
        }
        let auth = match tiktok::auth::Authorization::new() {
            Ok(auth) => auth,
            Err(_) => {
                self.tiktok.login = Login::Failed(tiktok::auth::loopback_error());
                cx.notify();
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.tiktok.login = Login::Waiting {
            url: auth.url.clone(),
            cancel: cancel.clone(),
        };
        cx.open_url(&auth.url);
        let job_cancel = cancel.clone();
        let job = network(move || auth.finish(&job_cancel));
        cx.spawn(async move |this, cx| {
            let result = job.recv().await.unwrap_or(Err(Error::Network.message()));
            this.update(cx, |m, cx| {
                if cancel.load(Ordering::Relaxed) || m.tiktok.shutting_down {
                    return;
                }
                match result {
                    Ok((account, info)) if m.tiktok.can_change_connection(m.engine.is_streaming()) => {
                        let first_connection = m.config.tiktok.is_none();
                        m.tiktok.validation += 1;
                        m.tiktok.checking = false;
                        m.config.tiktok = Some(account);
                        m.tiktok.access = Some(Ok(info));
                        m.tiktok.login = Login::Idle;
                        if m.tiktok.access() == Access::LegacyManual {
                            m.set_tiktok_mode(Mode::Manual, cx);
                        } else if first_connection {
                            m.set_tiktok_mode(Mode::Streamlabs, cx);
                        }
                        m.settings_changed(cx);
                        m.retry_tiktok_ends(cx);
                    }
                    Ok(_) => {
                        m.tiktok.login = Login::Failed(tr(
                            "Detén la transmisión para vincular la cuenta.",
                            "Stop streaming to connect the account.",
                        ));
                    }
                    Err(message) => m.tiktok.login = Login::Failed(message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn cancel_tiktok_login(&mut self, cx: &mut Context<Self>) {
        if let Login::Waiting { cancel, .. } = std::mem::take(&mut self.tiktok.login) {
            cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    fn disconnect_tiktok(&mut self, cx: &mut Context<Self>) {
        if !self.tiktok.can_change_connection(self.engine.is_streaming()) {
            return;
        }
        self.cancel_tiktok_login(cx);
        self.tiktok.validation += 1;
        self.tiktok.checking = false;
        self.tiktok.access = None;
        self.config.tiktok = None;
        if let Some(dest) = self.config.primary_destination(crate::config::Platform::TikTok)
            && self.config.automatic_tiktok(dest)
        {
            self.set_dest_flag(dest.id, false);
        }
        self.settings_changed(cx);
    }

    fn set_tiktok_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if !self.tiktok.can_change_connection(self.engine.is_streaming()) || self.config.tiktok_settings.mode == mode {
            return;
        }
        self.config.tiktok_settings.mode = mode;
        if let Some(dest) = self.config.primary_destination(crate::config::Platform::TikTok)
            && !self.config.destination_ready(dest)
        {
            self.set_dest_flag(dest.id, false);
        }
        self.settings_changed(cx);
    }

    pub(super) fn refresh_tiktok(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.config.tiktok.clone() else { return };
        if self.tiktok.checking {
            return;
        }
        self.tiktok.checking = true;
        self.tiktok.validation += 1;
        let validation = self.tiktok.validation;
        let job = network(move || tiktok::info(&account.token));
        cx.spawn(async move |this, cx| {
            let result = job.recv().await.unwrap_or(Err(Error::Network));
            this.update(cx, |m, cx| {
                if validation != m.tiktok.validation || m.tiktok.shutting_down {
                    return;
                }
                m.tiktok.checking = false;
                let retry_ends = matches!(&result, Ok(_) | Err(Error::Forbidden));
                m.tiktok.access = Some(result);
                if retry_ends {
                    m.retry_tiktok_ends(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn start_tiktok(&mut self, dest: u64, add_to_live: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.tiktok.preparing() || self.tiktok.shutting_down {
            return;
        }
        if self.tiktok.active.as_ref().is_some_and(|(id, _)| *id == dest) {
            return;
        }
        let main_hevc = self.config.output.encoder.is_hevc()
            && self
                .config
                .destinations
                .iter()
                .any(|d| d.id == dest && self.config.dest_canvas(d) == Canvas::Main);
        let blocked = if self.tiktok.uncertain {
            Some(tr(
                "Comprueba TikTok LIVE Center y confirma el resultado en Ajustes → Emisión.",
                "Check TikTok LIVE Center and confirm the result in Settings → Stream.",
            ))
        } else if self.config.tiktok.is_none() || self.tiktok.access() == Access::Reconnect {
            Some(Error::Auth.message())
        } else if !self.tiktok.access().allows_start() {
            Some(Error::Forbidden.message())
        } else if main_hevc {
            Some(tr(
                "TikTok requiere H.264. Activa el lienzo vertical para TikTok o elige H.264 en Ajustes → Salida.",
                "TikTok requires H.264. Use the vertical canvas for TikTok or choose H.264 in Settings → Output.",
            ))
        } else if self.config.tiktok_pending_end.iter().any(|room| {
            self.config
                .tiktok
                .as_ref()
                .is_some_and(|account| room.open_id == account.open_id)
        }) {
            self.retry_tiktok_ends(cx);
            Some(tr(
                "Hay un directo anterior pendiente de cerrar. Comprueba su estado y vuelve a intentarlo.",
                "A previous LIVE is still being closed. Check its status and try again.",
            ))
        } else {
            None
        };
        if let Some(message) = blocked {
            self.tiktok_start_failed(dest, add_to_live, message, window, cx);
            return;
        }
        let Some(account) = self.config.tiktok.clone() else { return };
        let settings = self.config.tiktok_settings.clone();
        self.tiktok.creating = Some(Creation {
            dest,
            cancelled: false,
            add_to_live,
            pending: None,
        });
        let job = network(move || {
            tiktok::start(&account.token, &settings).map(|stream| UnclaimedRoom {
                account,
                stream: Some(stream),
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.recv().await.unwrap_or(Err(Error::Network));
            this.update_in(cx, |m, window, cx| m.tiktok_room_created(result, window, cx))
                .ok();
        })
        .detach();
        cx.notify();
    }

    fn tiktok_room_created(&mut self, result: Result<UnclaimedRoom, Error>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(creation) = self.tiktok.creating.as_mut() else {
            return;
        };
        let room = match result {
            Ok(room) => room,
            Err(error) => {
                let creation = self.tiktok.creating.take().unwrap();
                match error {
                    Error::Auth | Error::Forbidden => self.tiktok.access = Some(Err(error)),
                    _ => (),
                }
                self.tiktok.uncertain = error.creation_uncertain() || error == Error::AlreadyLive;
                if !creation.cancelled && !self.tiktok.shutting_down {
                    self.tiktok_start_failed(creation.dest, creation.add_to_live, error.message(), window, cx);
                }
                cx.notify();
                return;
            }
        };
        let stream = room.stream.as_ref().expect("a new TikTok room has its response");
        let pending = PendingEnd {
            open_id: room.account.open_id.clone(),
            stream_id: stream.id.clone(),
        };
        creation.pending = Some(pending.clone());
        self.config.tiktok_pending_end.push(pending.clone());
        let config = self.config.clone();
        let seq = crate::config::next_save_seq();
        let saved = cx.background_spawn(async move { config.save_seq(seq).is_ok() });
        cx.spawn_in(window, async move |this, cx| {
            let saved = saved.await;
            this.update_in(cx, |m, window, cx| m.finish_tiktok_start(room, pending, saved, window, cx))
                .ok();
        })
        .detach();
    }

    fn finish_tiktok_start(
        &mut self,
        mut room: UnclaimedRoom,
        pending: PendingEnd,
        saved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(creation) = self.tiktok.creating.take() else { return };
        // During shutdown the drop handler can make the cleanup attempt even if
        // the async UI executor is already going away. Keep the saved ledger.
        if self.tiktok.shutting_down {
            return;
        }
        let valid = !creation.cancelled
            && self.engine.is_streaming() == creation.add_to_live
            && self
                .config
                .destinations
                .iter()
                .any(|d| d.id == creation.dest && d.enabled && self.config.automatic_tiktok(d));
        let stream = room.stream.take().expect("the TikTok room was not yet claimed");
        if !valid {
            self.end_tiktok(pending, cx);
            cx.notify();
            return;
        }
        let message = if !saved {
            tr(
                "No se pudo guardar el cierre pendiente del directo de TikTok.",
                "Couldn't save the pending TikTok LIVE cleanup.",
            )
        } else if stream.key.is_empty() || crate::engine::rtmp::parse_url(&stream.server).is_err() {
            Error::InvalidResponse.message()
        } else {
            let mut runtime = self.config.clone();
            let dest = runtime
                .destinations
                .iter_mut()
                .find(|d| d.id == creation.dest)
                .expect("the TikTok destination was validated");
            dest.server = stream.server;
            dest.key = stream.key;
            let result = if creation.add_to_live {
                let dest = dest.clone();
                self.engine.add_destination(&dest, &runtime)
            } else {
                self.start_runtime_stream(&runtime, cx)
            };
            if result.is_ok() {
                self.tiktok.active = Some((creation.dest, pending));
                self.stats = self.engine.stats();
                cx.notify();
                return;
            }
            tr(
                "El motor de emisión no pudo iniciar TikTok.",
                "The streaming engine couldn't start TikTok.",
            )
        };
        self.end_tiktok(pending, cx);
        self.tiktok_start_failed(creation.dest, creation.add_to_live, message, window, cx);
        cx.notify();
    }

    fn tiktok_start_failed(
        &mut self,
        id: u64,
        add_to_live: bool,
        message: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = tr("No se pudo iniciar TikTok LIVE", "Couldn't start TikTok LIVE");
        if add_to_live {
            self.set_dest_flag(id, false);
            self.settings_changed(cx);
        }
        if !add_to_live
            && self
                .config
                .destinations
                .iter()
                .any(|d| d.id != id && d.enabled && self.config.destination_ready(d))
        {
            let answer = window.prompt(
                PromptLevel::Warning,
                title,
                Some(message),
                &[
                    tr("Emitir a los demás destinos", "Stream to the other destinations"),
                    tr("Cancelar", "Cancel"),
                ],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                if answer.await == Ok(0) {
                    this.update_in(cx, |m, window, cx| {
                        if m.tiktok.preparing() || m.tiktok.shutting_down {
                            return;
                        }
                        let mut runtime = m.config.clone();
                        runtime.destinations.retain(|d| d.id != id);
                        m.start_regular_stream(&runtime, window, cx);
                    })
                    .ok();
                }
            })
            .detach();
        } else {
            window.push_notification(Notification::error(message).title(title), cx);
        }
    }

    pub(super) fn stop_tiktok(&mut self, dest: Option<u64>, cx: &mut Context<Self>) {
        if let Some(creation) = &mut self.tiktok.creating
            && dest.is_none_or(|id| id == creation.dest)
        {
            creation.cancelled = true;
        }
        if self
            .tiktok
            .active
            .as_ref()
            .is_some_and(|(id, _)| dest.is_none_or(|dest| dest == *id))
            && let Some((_, room)) = self.tiktok.active.take()
        {
            self.end_tiktok(room, cx);
        }
    }

    pub(super) fn shutdown_tiktok(&mut self, cx: &mut Context<Self>) {
        self.tiktok.shutting_down = true;
        self.cancel_tiktok_login(cx);
        self.stop_tiktok(None, cx);
    }

    fn retry_tiktok_ends(&mut self, cx: &mut Context<Self>) {
        for room in self.config.tiktok_pending_end.clone() {
            if self.tiktok.active.as_ref().is_none_or(|(_, active)| active != &room)
                && self.tiktok.creating.as_ref().and_then(|create| create.pending.as_ref()) != Some(&room)
            {
                self.end_tiktok(room, cx);
            }
        }
    }

    fn end_tiktok(&mut self, room: PendingEnd, cx: &mut Context<Self>) {
        let Some(account) = self.config.tiktok.as_ref().filter(|a| a.open_id == room.open_id) else {
            return;
        };
        if self.tiktok.ending.contains_key(&room) {
            return;
        }
        let finished = Arc::new(AtomicBool::new(false));
        self.tiktok.ending.insert(room.clone(), finished.clone());
        let account = account.clone();
        let id = room.stream_id.clone();
        let token = account.token.clone();
        let job = network(move || {
            let result = tiktok::end(&token, &id);
            finished.store(true, Ordering::Release);
            result
        });
        cx.spawn(async move |this, cx| {
            let result = job.recv().await.unwrap_or(Err(Error::Network));
            this.update(cx, |m, cx| {
                m.tiktok.ending.remove(&room);
                match result {
                    Ok(()) => {
                        m.config.tiktok_pending_end.retain(|entry| entry != &room);
                        m.settings_changed(cx);
                    }
                    Err(Error::Auth) if m.config.tiktok.as_ref() == Some(&account) => {
                        m.tiktok.access = Some(Err(Error::Auth));
                    }
                    Err(_) => log::warn!("{}", tr("Cierre de TikTok LIVE pendiente.", "TikTok LIVE cleanup pending.")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

pub(super) fn settings_block(main: &Entity<MainView>, cx: &App) -> Div {
    let m = main.read(cx);
    let state = &m.tiktok;
    let can_change = state.can_change_connection(m.engine.is_streaming());
    let waiting = matches!(state.login, Login::Waiting { .. });
    let account = m.config.tiktok.as_ref();
    let mode = m.config.tiktok_settings.mode;
    let muted = cx.theme().muted_foreground;
    let connection = match &state.login {
        Login::Waiting { url, .. } => {
            let url = url.clone();
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .child(tr("Autoriza el acceso en tu navegador.", "Authorize access in your browser.")),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("tiktok-reopen")
                                .small()
                                .outline()
                                .label(tr("Abrir de nuevo", "Open again"))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                        .child(
                            Button::new("tiktok-cancel-login")
                                .small()
                                .outline()
                                .label(tr("Cancelar", "Cancel"))
                                .on_click(on(main, |m, _: &ClickEvent, _, cx| m.cancel_tiktok_login(cx))),
                        ),
                )
        }
        _ => {
            let connect = Button::new("tiktok-connect")
                .small()
                .primary()
                .disabled(!can_change)
                .label(if account.is_some() {
                    tr("Reconectar", "Reconnect")
                } else {
                    tr("Conectar con TikTok", "Connect with TikTok")
                })
                .on_click(on(main, |m, _: &ClickEvent, _, cx| m.begin_tiktok_login(cx)));
            v_flex().gap_2().child(
                h_flex()
                    .gap_2()
                    .child(div().debug_selector(|| "tiktok-connect".into()).child(connect))
                    .when(account.is_some(), |el| {
                        el.child(
                            Button::new("tiktok-disconnect")
                                .small()
                                .outline()
                                .disabled(!can_change)
                                .label(tr("Desconectar", "Disconnect"))
                                .on_click(on(main, |m, _: &ClickEvent, _, cx| m.disconnect_tiktok(cx))),
                        )
                    }),
            )
        }
    };
    let access = state.access();
    let mut panel = v_flex().gap_2().child(connection);
    if let Login::Failed(message) = state.login {
        panel = panel.child(div().text_xs().text_color(palette::warn()).child(message));
    }
    if let Some(account) = account {
        let access_message = if state.checking {
            tr("Comprobando acceso a LIVE…", "Checking LIVE access…")
        } else {
            match access {
                Access::Approved => tr("Acceso a LIVE aprobado.", "LIVE access approved."),
                Access::LegacyManual => tr(
                    "Esta cuenta tiene acceso RTMP clásico desde LIVE Center.",
                    "This account has classic RTMP access from LIVE Center.",
                ),
                Access::Denied if matches!(&state.access, Some(Ok(info)) if info.rejected()) => tr(
                    "TikTok rechazó la solicitud de acceso a LIVE.",
                    "TikTok rejected the LIVE access request.",
                ),
                Access::Denied => tr(
                    "TikTok requiere aprobar el acceso a LIVE.",
                    "TikTok requires LIVE access approval.",
                ),
                Access::Reconnect => Error::Auth.message(),
                Access::Unknown => tr("Acceso a LIVE pendiente de confirmar.", "LIVE access is unconfirmed."),
            }
        };
        panel = panel
            .child(div().text_sm().child(trf!("Conectado como {}", "Connected as {}", account.username)))
            .child(div().text_xs().text_color(if access.allows_start() { muted } else { palette::warn() }).child(access_message))
            .child(h_flex().gap_2()
                .child(Button::new("tiktok-refresh").outline().small().disabled(state.checking || waiting)
                    .label(tr("Comprobar acceso", "Check access"))
                    .on_click(on(main, |m, _: &ClickEvent, _, cx| m.refresh_tiktok(cx))))
                .when(access == Access::LegacyManual, |el| el.child(Button::new("tiktok-producer").outline().small()
                    .label("LIVE Center").on_click(|_, _, cx| cx.open_url(PRODUCER))))
                .when(access == Access::Denied, |el| el.child(Button::new("tiktok-apply").outline().small()
                    .label(tr("Solicitar acceso", "Apply for access"))
                    .on_click(|_, _, cx| cx.open_url(tr(
                        "https://www.tiktok.com/falcon/live_g/live_access_pc_apply/intro/index.html?id=GL6399433079641606942&lang=es",
                        "https://www.tiktok.com/falcon/live_g/live_access_pc_apply/intro/index.html?id=GL6399433079641606942&lang=en",
                    ))))));
    } else if !waiting {
        panel = panel.child(div().text_xs().text_color(muted).child(tr(
            "Vincula tu cuenta en Streamlabs para preparar TikTok LIVE desde Midulive.",
            "Connect your account in Streamlabs to set up TikTok LIVE from Midulive.",
        )));
    }
    panel = panel.child(
        h_flex()
            .gap_2()
            .child(
                Button::new("tiktok-auto-mode")
                    .small()
                    .disabled(!can_change || waiting || access == Access::LegacyManual)
                    .map(|b| if mode == Mode::Streamlabs { b.primary() } else { b.outline() })
                    .label(tr("Automático (Streamlabs)", "Automatic (Streamlabs)"))
                    .on_click(on(main, |m, _: &ClickEvent, _, cx| m.set_tiktok_mode(Mode::Streamlabs, cx))),
            )
            .child(
                Button::new("tiktok-manual-mode")
                    .small()
                    .disabled(!can_change || waiting)
                    .map(|b| if mode == Mode::Manual { b.primary() } else { b.outline() })
                    .label(tr("RTMP manual", "Manual RTMP"))
                    .on_click(on(main, |m, _: &ClickEvent, _, cx| m.set_tiktok_mode(Mode::Manual, cx))),
            ),
    );
    if state.uncertain {
        panel = panel
            .child(div().text_xs().text_color(palette::warn()).child(tr(
                "Confirma que no quede ningún directo abierto antes de iniciar otro.",
                "Confirm that no LIVE is still open before starting another.",
            )))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("tiktok-monitor")
                            .outline()
                            .small()
                            .label("LIVE Center")
                            .on_click(|_, _, cx| cx.open_url(LIVE_CENTER)),
                    )
                    .child(
                        Button::new("tiktok-ack-start")
                            .outline()
                            .small()
                            .label(tr("Ya lo comprobé", "I've checked"))
                            .on_click(on(main, |m, _: &ClickEvent, _, cx| {
                                m.tiktok.uncertain = false;
                                cx.notify();
                            })),
                    ),
            );
    }
    panel
}
