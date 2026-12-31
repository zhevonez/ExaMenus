use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use exa_core::placeholders::PlaceholderSnapshot;
use exa_core::text::legacy;
use exa_core::uuid::ExaUuid;
use pumpkin_plugin_api::events::{
    DialogClickActionEvent, EventHandler, EventPriority, EventRef, PlayerLeaveEvent,
};
use pumpkin_plugin_api::java_dialogs::{
    Action as DialogAction, ActionButton, CustomClickAction, Dialog, DialogBody, DialogType,
    Link as DialogLink, LinkLabel as DialogLinkLabel,
};
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{Context, LocalBoxFuture, Server};

use crate::menu_gui::{
    DetachedClickArgs, ExaMenusState, PreparedMenuData, VisibleButtonEntry,
    collect_visible_buttons, execute_button_click_detached, extend_snapshot_with_cooldown,
    send_preview_inspection_detached,
};
use crate::registry::{CompiledButton, CompiledMenu};
use crate::schema::{MenuDialogType, MenuRenderMode, ServerLinkDef, is_valid_url_or_placeholder};

/// Пространство имён ResourceLocation для `CustomClickAction.id` (`examenus:s<session>_<token>`).
/// В Minecraft Java 1.21.6+ путь `Identifier` допускает только `[a-z0-9/._-]` (без второго `:`).
const DIALOG_ID_PREFIX: &str = "examenus:s";

type ConfirmCallback = Arc<dyn Fn(ExaUuid, Server) -> LocalBoxFuture<'static, ()> + Send + Sync>;

struct DialogMenuSession {
    session_id: u64,
    state: Arc<ExaMenusState>,
    menu: Arc<CompiledMenu>,
    snapshot: PlaceholderSnapshot,
    locals: HashMap<String, String>,
    locale: String,
    default_locale: String,
    preview_mode: bool,
    args: Vec<String>,
    page: usize,
    /// Индекс кнопки в списке диалога -> видимая запись (слот, кнопка, опциональный локальный снимок пагинации).
    buttons: HashMap<usize, VisibleButtonEntry>,
}

struct DialogConfirmSession {
    session_id: u64,
    on_confirm: ConfirmCallback,
    on_cancel: ConfirmCallback,
}

enum ActiveDialogEntry {
    Menu(Arc<DialogMenuSession>),
    Confirm(DialogConfirmSession),
}

/// Потокобезопасный маршрутизатор кликов по кнопкам нативных Java 1.21.6+ Dialogs.
/// Хранит ровно одну активную сессию на игрока вместо N отдельных замыканий.
pub struct DialogManager {
    next_session_id: AtomicU64,
    sessions: RwLock<HashMap<ExaUuid, ActiveDialogEntry>>,
}

impl DialogManager {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_session_id: AtomicU64::new(1),
            sessions: RwLock::new(HashMap::new()),
        })
    }

    pub fn register_events(self: &Arc<Self>, context: &Context) {
        context.register_event_handler::<DialogClickActionEvent, _>(
            DialogClickHandler(Arc::clone(self)),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<PlayerLeaveEvent, _>(
            DialogLeaveHandler(Arc::clone(self)),
            EventPriority::Normal,
            false,
        );
    }

    fn clear_player(&self, player_uuid: ExaUuid) {
        let mut map = self
            .sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.remove(&player_uuid);
    }

    fn next_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    fn set_session(&self, player_uuid: ExaUuid, entry: ActiveDialogEntry) {
        let mut map = self
            .sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.insert(player_uuid, entry);
    }

    fn take_matching_session(
        &self,
        player_uuid: ExaUuid,
        session_id: u64,
    ) -> Option<ActiveDialogEntry> {
        let mut map = self
            .sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let matches = match map.get(&player_uuid) {
            Some(ActiveDialogEntry::Menu(s)) => s.session_id == session_id,
            Some(ActiveDialogEntry::Confirm(c)) => c.session_id == session_id,
            None => false,
        };
        if matches {
            map.remove(&player_uuid)
        } else {
            None
        }
    }

    pub fn shutdown(&self) {
        let mut map = self
            .sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.clear();
    }
}

fn format_dialog_action_id(session_id: u64, token: &str) -> String {
    format!("{DIALOG_ID_PREFIX}{session_id}_{token}")
}

fn parse_dialog_action_id(raw: &str) -> Option<(u64, &str)> {
    let rest = raw.strip_prefix(DIALOG_ID_PREFIX)?;
    let (sid_str, token) = rest.split_once('_')?;
    let session_id = sid_str.parse::<u64>().ok()?;
    Some((session_id, token))
}

struct DialogClickHandler(Arc<DialogManager>);

impl EventHandler<DialogClickActionEvent> for DialogClickHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, DialogClickActionEvent>) {
        let Ok(mut ev) = event.get() else {
            return;
        };
        if ev.cancelled {
            return;
        }
        let (session_id, token) = {
            let Some((sid, tok)) = parse_dialog_action_id(&ev.id) else {
                return;
            };
            (sid, tok.to_owned())
        };

        let player_uuid = ExaUuid::from_wit(ev.player.get_id());
        let Some(entry) = self.0.take_matching_session(player_uuid, session_id) else {
            return;
        };

        ev.cancelled = true;
        let _ = event.set(ev);

        match entry {
            ActiveDialogEntry::Menu(session) => {
                if token == "close" {
                    return;
                }
                let Ok(idx) = token.parse::<usize>() else {
                    return;
                };
                let Some(visible_entry) = session.buttons.get(&idx) else {
                    return;
                };
                let Some(player) = server.get_player_by_uuid(player_uuid.to_wit()) else {
                    return;
                };

                if !session
                    .state
                    .check_non_gui_click_cooldown(player_uuid, session.menu.click_cooldown_ms)
                {
                    return;
                }

                let effective_snap = visible_entry
                    .item_snapshot
                    .as_ref()
                    .unwrap_or(&session.snapshot);

                if session.preview_mode {
                    send_preview_inspection_detached(
                        &session.state,
                        &player,
                        player_uuid,
                        &session.menu,
                        visible_entry.slot,
                        &visible_entry.button,
                        effective_snap,
                        &session.locale,
                    )
                    .await;
                    return;
                }

                let mut effective_locals = session.locals.clone();
                if let Some(ref extra) = visible_entry.item_locals {
                    effective_locals.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
                }

                execute_button_click_detached(DetachedClickArgs {
                    state: &session.state,
                    server: &server,
                    player: &player,
                    player_uuid,
                    menu: &session.menu,
                    button: &visible_entry.button,
                    snapshot: effective_snap,
                    locals: &effective_locals,
                    locale: &session.locale,
                    default_locale: &session.default_locale,
                    is_preview: false,
                    raw_args: &session.args,
                    page: session.page,
                    origin_mode: MenuRenderMode::JavaDialog,
                })
                .await;
            }
            ActiveDialogEntry::Confirm(confirm) => {
                if token == "yes" {
                    (confirm.on_confirm)(player_uuid, server).await;
                } else {
                    (confirm.on_cancel)(player_uuid, server).await;
                }
            }
        }
    }
}

struct DialogLeaveHandler(Arc<DialogManager>);

impl EventHandler<PlayerLeaveEvent> for DialogLeaveHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        let uuid = ExaUuid::from_wit(ev.player.get_id());
        self.0.clear_player(uuid);
    }
}

/// Открывает нативный Java 1.21.6+ `Confirmation` диалог для действия `[confirm]`.
#[allow(clippy::too_many_arguments)]
pub async fn open_java_confirm_dialog(
    state: &Arc<ExaMenusState>,
    player: &Player,
    title_text: &str,
    message_text: &str,
    confirm_label: &str,
    cancel_label: &str,
    on_confirm: ConfirmCallback,
    on_cancel: ConfirmCallback,
) -> bool {
    let Some(java) = player.as_java() else {
        return false;
    };

    let player_uuid = ExaUuid::from_wit(player.get_id());
    let session_id = state.dialogs.next_id();
    let yes_id = format_dialog_action_id(session_id, "yes");
    let no_id = format_dialog_action_id(session_id, "no");

    state.dialogs.set_session(
        player_uuid,
        ActiveDialogEntry::Confirm(DialogConfirmSession {
            session_id,
            on_confirm,
            on_cancel,
        }),
    );

    let dialog = Dialog {
        title: legacy(title_text),
        type_: DialogType::Confirmation,
        body: vec![DialogBody::PlainMessage(legacy(message_text))],
        inputs: Vec::new(),
        buttons: vec![
            ActionButton {
                text: legacy(confirm_label),
                tooltip: None,
                width: Some(150),
                action: DialogAction::CustomClick(CustomClickAction {
                    id: yes_id,
                    payload: None,
                }),
            },
            ActionButton {
                text: legacy(cancel_label),
                tooltip: None,
                width: Some(150),
                action: DialogAction::CustomClick(CustomClickAction {
                    id: no_id,
                    payload: None,
                }),
            },
        ],
        links: Vec::new(),
        after_action: None,
        can_close_with_escape: true,
        external_title: None,
    };

    java.show_dialog(dialog).await;
    true
}

/// Рендерит скомпилированное меню в нативный Java 1.21.6+ `Dialog`.
///
/// Возвращает `true`, если диалог показан Java-игроку; `false` если игрок не на Java Edition.
pub async fn open_java_dialog_menu(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    prepared: PreparedMenuData,
) -> bool {
    let Some(java) = player.as_java() else {
        return false;
    };

    let player_uuid = ExaUuid::from_wit(player.get_id());
    let visible = collect_visible_buttons(
        state,
        server,
        player,
        player_uuid,
        &prepared.menu,
        &prepared.snapshot,
        &prepared.locals,
        prepared.page,
        prepared.menu.dialog.hide_decorative,
        false,
    )
    .await;

    let session_id = state.dialogs.next_id();

    let raw_title = prepared
        .menu
        .title
        .resolve(&prepared.locale, &prepared.default_locale);
    let rendered_title = prepared.snapshot.apply(raw_title);
    let title = if prepared.preview_mode {
        legacy(&format!("&d[PREVIEW:{}] &r{rendered_title}", prepared.locale))
    } else {
        legacy(&rendered_title)
    };

    let mut body = Vec::new();
    for line in &prepared.menu.dialog.body {
        let text = prepared
            .snapshot
            .apply(line.resolve(&prepared.locale, &prepared.default_locale));
        if !text.trim().is_empty() {
            body.push(DialogBody::PlainMessage(legacy(&text)));
        }
    }

    let mut buttons = Vec::with_capacity(visible.len());
    let mut session_buttons: HashMap<usize, VisibleButtonEntry> = HashMap::with_capacity(visible.len());

    for (idx, entry) in visible.into_iter().enumerate() {
        let base_snap = entry.item_snapshot.as_ref().unwrap_or(&prepared.snapshot);
        let btn_snap: Cow<'_, PlaceholderSnapshot> = if entry.button.has_cooldown_tracking() {
            let cd_key = entry.button.cooldown_key(&prepared.menu.id);
            let rem = state.button_cooldowns.remaining(player_uuid, &cd_key);
            Cow::Owned(extend_snapshot_with_cooldown(base_snap, rem))
        } else {
            Cow::Borrowed(base_snap)
        };

        let btn_text = entry
            .button
            .name
            .as_ref()
            .map(|n| btn_snap.apply(n.resolve(&prepared.locale, &prepared.default_locale)))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| entry.button.id.clone());

        let tooltip = build_dialog_tooltip(
            &entry.button,
            entry.slot,
            &btn_snap,
            &prepared.locale,
            &prepared.default_locale,
            prepared.preview_mode,
        );

        let width = entry
            .button
            .dialog_width
            .or(prepared.menu.dialog.button_width)
            .map(|w| w.clamp(1, 1024));

        let action = if let Some(url) =
            resolve_dialog_open_url(&entry.button, &btn_snap, prepared.preview_mode)
        {
            DialogAction::OpenUrl(url)
        } else {
            let action_id = format_dialog_action_id(session_id, &idx.to_string());
            session_buttons.insert(idx, entry);
            DialogAction::CustomClick(CustomClickAction {
                id: action_id,
                payload: None,
            })
        };

        buttons.push(ActionButton {
            text: legacy(&btn_text),
            tooltip: tooltip.map(|t| legacy(&t)),
            width,
            action,
        });
    }

    let requested_type = prepared.menu.dialog.dialog_type.unwrap_or_default();
    let cfg = state.config();
    let source_links: &[ServerLinkDef] =
        if prepared.menu.dialog.links.is_empty() && requested_type == MenuDialogType::ServerLinks {
            &cfg.server_links.links
        } else {
            &prepared.menu.dialog.links
        };

    let mut links = Vec::new();
    for link_def in source_links {
        if let Some(ref perm) = link_def.permission {
            let resolved_perm = prepared.snapshot.apply(perm);
            let trimmed_perm = resolved_perm.trim();
            if !trimmed_perm.is_empty() && !player.has_permission(trimmed_perm.to_owned()).await {
                continue;
            }
        }
        let url = prepared.snapshot.apply(&link_def.url).trim().to_owned();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }
        let label = if let Some(known) = link_def.known {
            DialogLinkLabel::BuiltIn(known.to_dialog_link_type())
        } else if let Some(ref custom) = link_def.label {
            let text = prepared
                .snapshot
                .apply(custom.resolve(&prepared.locale, &prepared.default_locale));
            if text.trim().is_empty() {
                continue;
            }
            DialogLinkLabel::Custom(legacy(&text))
        } else {
            continue;
        };
        links.push(DialogLink { label, url });
    }

    // Гарантируем строгие инварианты протокола Minecraft Java 1.21.6+ для каждого DialogType:
    // - Confirmation требует ровно 2 кнопки (yes/no)
    // - Notice допускает не более 1 кнопки
    // - MultiAction требует >= 1 кнопку (пустой массив actions отклоняется клиентом!)
    let mut dialog_type = match requested_type {
        MenuDialogType::MultiAction => DialogType::MultiAction,
        MenuDialogType::Notice => {
            if buttons.len() > 1 {
                tracing::warn!(
                    menu = %prepared.menu.id,
                    buttons = buttons.len(),
                    "Java Dialog 'notice' has >1 button; falling back to multi_action"
                );
                DialogType::MultiAction
            } else {
                DialogType::Notice
            }
        }
        MenuDialogType::Confirmation => {
            if buttons.len() != 2 {
                tracing::warn!(
                    menu = %prepared.menu.id,
                    buttons = buttons.len(),
                    "Java Dialog 'confirmation' requires exactly 2 buttons; falling back to multi_action"
                );
                DialogType::MultiAction
            } else {
                DialogType::Confirmation
            }
        }
        MenuDialogType::ServerLinks => DialogType::ServerLinks,
    };

    if matches!(dialog_type, DialogType::MultiAction) && buttons.is_empty() {
        let close_label = state.app.i18n.tr(&prepared.locale, "dialog.close_button", &[]);
        buttons.push(ActionButton {
            text: legacy(&close_label),
            tooltip: None,
            width: Some(150),
            action: DialogAction::CustomClick(CustomClickAction {
                id: format_dialog_action_id(session_id, "close"),
                payload: None,
            }),
        });
    } else if matches!(dialog_type, DialogType::ServerLinks) && links.is_empty() && !buttons.is_empty() {
        dialog_type = DialogType::MultiAction;
    }

    let external_title = prepared
        .menu
        .dialog
        .external_title
        .as_ref()
        .map(|t| {
            let s = prepared
                .snapshot
                .apply(t.resolve(&prepared.locale, &prepared.default_locale));
            legacy(&s)
        });

    let menu_id_log = prepared.menu.id.clone();
    let can_close_with_escape = prepared.menu.dialog.can_close_with_escape.unwrap_or(true);
    let btn_count_log = buttons.len();
    let link_count_log = links.len();

    state.dialogs.set_session(
        player_uuid,
        ActiveDialogEntry::Menu(Arc::new(DialogMenuSession {
            session_id,
            state: Arc::clone(state),
            menu: prepared.menu,
            snapshot: prepared.snapshot,
            locals: prepared.locals,
            locale: prepared.locale,
            default_locale: prepared.default_locale,
            preview_mode: prepared.preview_mode,
            args: prepared.args,
            page: prepared.page,
            buttons: session_buttons,
        })),
    );

    let dialog = Dialog {
        title,
        type_: dialog_type,
        body,
        inputs: Vec::new(),
        buttons,
        links,
        after_action: None,
        can_close_with_escape,
        external_title,
    };

    tracing::debug!(
        menu = %menu_id_log,
        version = ?java.get_version(),
        buttons = btn_count_log,
        links = link_count_log,
        "sending Java 1.21.6+ Dialog to player"
    );

    java.show_dialog(dialog).await;
    true
}

fn build_dialog_tooltip(
    btn: &CompiledButton,
    slot: u32,
    snap: &PlaceholderSnapshot,
    locale: &str,
    default_locale: &str,
    preview_mode: bool,
) -> Option<String> {
    let mut lines: Vec<String> = btn
        .lore
        .as_ref()
        .map(|l| snap.apply_vec(l.resolve(locale, default_locale)))
        .unwrap_or_default();

    if preview_mode {
        lines.push(format!(
            "&d[Preview] &f{} &8| &7Slot: &e{} &8| &7P: &e{}",
            btn.id, slot, btn.priority
        ));
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn resolve_dialog_open_url(
    btn: &CompiledButton,
    snap: &PlaceholderSnapshot,
    preview_mode: bool,
) -> Option<String> {
    if preview_mode {
        return None;
    }
    let raw_url = btn.dialog_url.as_deref()?;
    let url = snap.apply(raw_url).trim().to_owned();
    if is_valid_url_or_placeholder(&url) && !url.contains('%') {
        Some(url)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialog_action_id_is_valid_minecraft_resource_location() {
        let id = format_dialog_action_id(42, "3");
        assert_eq!(id, "examenus:s42_3");
        // В Minecraft ResourceLocation допускается ровно одно двоеточие
        assert_eq!(id.matches(':').count(), 1);
        let (ns, path) = id.split_once(':').unwrap();
        assert!(ns.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.')));
        assert!(path.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.' | '/')));
        assert_eq!(parse_dialog_action_id(&id), Some((42, "3")));
        assert_eq!(parse_dialog_action_id("examenus:s7_yes"), Some((7, "yes")));
        assert_eq!(parse_dialog_action_id("other:s1_0"), None);
    }
}
