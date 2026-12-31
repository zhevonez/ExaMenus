use std::borrow::Cow;
use std::sync::Arc;

use exa_core::forms::{BedrockCustomForm, BedrockModalForm, BedrockSimpleForm};
use exa_core::placeholders::PlaceholderSnapshot;
use exa_core::uuid::ExaUuid;
use pumpkin_plugin_api::host::forms::ImageType;
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{LocalBoxFuture, Server};

use crate::menu_gui::{
    DetachedClickArgs, ExaMenusState, PreparedMenuData, VisibleButtonEntry,
    collect_visible_buttons, execute_button_click_detached, extend_snapshot_with_cooldown,
    run_close_actions_for_player, send_preview_inspection_detached,
};
use crate::registry::CompiledButton;
use crate::schema::MenuRenderMode;

type ModalCallback = Arc<dyn Fn(ExaUuid, Server) -> LocalBoxFuture<'static, ()> + Send + Sync>;
type InputCallback =
    Arc<dyn Fn(ExaUuid, Server, Option<String>) -> LocalBoxFuture<'static, ()> + Send + Sync>;

/// Открывает нативную Bedrock `ModalForm` (Да / Нет) для действия `[confirm]`.
#[allow(clippy::too_many_arguments)]
pub async fn open_bedrock_confirm_form(
    state: &Arc<ExaMenusState>,
    player: &Player,
    title: String,
    content: String,
    confirm_label: String,
    cancel_label: String,
    on_confirm: ModalCallback,
    on_cancel: ModalCallback,
) -> bool {
    if player.as_bedrock().is_none() {
        return false;
    }

    let form = BedrockModalForm::new(title, content, confirm_label, cancel_label);
    state
        .forms
        .open_modal(player, form, move |reply| {
            let yes_cb = Arc::clone(&on_confirm);
            let no_cb = Arc::clone(&on_cancel);
            async move {
                if reply.response == Some(true) {
                    yes_cb(reply.player_uuid, reply.server).await;
                } else {
                    no_cb(reply.player_uuid, reply.server).await;
                }
            }
        })
        .await
}

/// Открывает нативную Bedrock `CustomForm` с полем ввода текста для действия `[prompt]`.
pub async fn open_bedrock_prompt_form(
    state: &Arc<ExaMenusState>,
    player: &Player,
    title: String,
    prompt_label: String,
    placeholder: String,
    on_submit: InputCallback,
) -> bool {
    if player.as_bedrock().is_none() {
        return false;
    }

    let form = BedrockCustomForm::new(title).input(prompt_label, placeholder, "");
    state
        .forms
        .open_custom(player, form, move |reply| {
            let cb = Arc::clone(&on_submit);
            async move {
                let value = reply
                    .response
                    .and_then(|vals| vals.get_str(0).map(str::to_owned));
                cb(reply.player_uuid, reply.server, value).await;
            }
        })
        .await
}

/// Автоматически рендерит скомпилированное меню в нативную Bedrock `SimpleForm`.
///
/// Возвращает `true`, если форма отправлена Bedrock-клиенту; `false` для Java-клиента (fallback на GUI).
pub async fn open_bedrock_form_menu(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    prepared: PreparedMenuData,
) -> bool {
    if player.as_bedrock().is_none() {
        return false;
    }

    let player_uuid = ExaUuid::from_wit(player.get_id());
    let mut visible = collect_visible_buttons(
        state,
        server,
        player,
        player_uuid,
        &prepared.menu,
        &prepared.snapshot,
        &prepared.locals,
        prepared.page,
        prepared.menu.bedrock.hide_decorative,
        true,
    )
    .await;

    let raw_title = prepared
        .menu
        .title
        .resolve(&prepared.locale, &prepared.default_locale);
    let rendered_title = prepared.snapshot.apply(raw_title);
    let title = if prepared.preview_mode {
        format!("&d[PREVIEW:{}] &r{rendered_title}", prepared.locale)
    } else {
        rendered_title
    };

    let (content, promoted_idx) = build_bedrock_content(&prepared, &visible);
    if let Some(rm_idx) = promoted_idx {
        visible.remove(rm_idx);
    }

    let mut form = BedrockSimpleForm::new(title, content);

    for entry in &visible {
        let base_snap = entry.item_snapshot.as_ref().unwrap_or(&prepared.snapshot);
        let btn_snap: Cow<'_, PlaceholderSnapshot> = if entry.button.has_cooldown_tracking() {
            let cd_key = entry.button.cooldown_key(&prepared.menu.id);
            let rem = state.button_cooldowns.remaining(player_uuid, &cd_key);
            Cow::Owned(extend_snapshot_with_cooldown(base_snap, rem))
        } else {
            Cow::Borrowed(base_snap)
        };

        let label = format_bedrock_button_label(
            &entry.button,
            &btn_snap,
            &prepared.locale,
            &prepared.default_locale,
            prepared.preview_mode,
        );

        if let Some(ref raw_img) = entry.button.bedrock_image {
            let resolved = btn_snap.apply(raw_img);
            let trimmed = resolved.trim();
            if !trimmed.is_empty() {
                let img_type =
                    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                        ImageType::Url
                    } else {
                        ImageType::Path
                    };
                form = form.button_with_image(label, img_type, trimmed);
                continue;
            }
        }
        form = form.button(label);
    }

    let st_cb = Arc::clone(state);
    let menu_cb = Arc::clone(&prepared.menu);
    let snap_cb = prepared.snapshot;
    let locals_cb = prepared.locals;
    let locale_cb = prepared.locale;
    let def_loc_cb = prepared.default_locale;
    let preview_cb = prepared.preview_mode;
    let args_cb = prepared.args;
    let page_cb = prepared.page;

    state
        .forms
        .open_simple(player, form, move |reply| {
            let st = Arc::clone(&st_cb);
            let menu = Arc::clone(&menu_cb);
            let snap = snap_cb.clone();
            let locals = locals_cb.clone();
            let locale = locale_cb.clone();
            let default_locale = def_loc_cb.clone();
            let raw_args = args_cb.clone();
            let buttons = visible.clone();

            async move {
                let Some(p) = reply.server.get_player_by_uuid(reply.player_uuid.to_wit()) else {
                    return;
                };

                let Some(idx) = reply.response else {
                    if !preview_cb {
                        run_close_actions_for_player(
                            &st,
                            &reply.server,
                            &p,
                            reply.player_uuid,
                            &menu,
                            &snap,
                            &locals,
                        )
                        .await;
                    }
                    return;
                };

                if !st.check_non_gui_click_cooldown(reply.player_uuid, menu.click_cooldown_ms) {
                    return;
                }

                let Some(entry) = buttons.get(idx) else {
                    return;
                };

                let effective_snap = entry.item_snapshot.as_ref().unwrap_or(&snap);

                if preview_cb {
                    send_preview_inspection_detached(
                        &st,
                        &p,
                        reply.player_uuid,
                        &menu,
                        entry.slot,
                        &entry.button,
                        effective_snap,
                        &locale,
                    )
                    .await;
                    return;
                }

                let mut effective_locals = locals.clone();
                if let Some(ref extra) = entry.item_locals {
                    effective_locals.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
                }

                execute_button_click_detached(DetachedClickArgs {
                    state: &st,
                    server: &reply.server,
                    player: &p,
                    player_uuid: reply.player_uuid,
                    menu: &menu,
                    button: &entry.button,
                    snapshot: effective_snap,
                    locals: &effective_locals,
                    locale: &locale,
                    default_locale: &default_locale,
                    is_preview: false,
                    raw_args: &raw_args,
                    page: page_cb,
                    origin_mode: MenuRenderMode::BedrockForm,
                })
                .await;
            }
        })
        .await
}

fn build_bedrock_content(
    prepared: &PreparedMenuData,
    visible: &[VisibleButtonEntry],
) -> (String, Option<usize>) {
    if let Some(ref custom) = prepared.menu.bedrock.content {
        let resolved = custom.resolve(&prepared.locale, &prepared.default_locale);
        if !resolved.trim().is_empty() {
            return (prepared.snapshot.apply(resolved), None);
        }
    }

    // Если явного content нет, но есть чисто информационная кнопка без действий —
    // поднимаем её лор в шапку и исключаем саму кнопку из списка кликабельных кнопок.
    for (idx, entry) in visible.iter().enumerate() {
        if !entry.button.has_any_action()
            && let Some(ref lore) = entry.button.lore
        {
            let lines = lore.resolve(&prepared.locale, &prepared.default_locale);
            if !lines.is_empty() {
                let snap = entry.item_snapshot.as_ref().unwrap_or(&prepared.snapshot);
                return (snap.apply_vec(lines).join("\n"), Some(idx));
            }
        }
    }

    (String::new(), None)
}

fn format_bedrock_button_label(
    btn: &CompiledButton,
    snap: &PlaceholderSnapshot,
    locale: &str,
    default_locale: &str,
    preview_mode: bool,
) -> String {
    let base_name = btn
        .name
        .as_ref()
        .map(|n| snap.apply(n.resolve(locale, default_locale)))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| btn.id.clone());

    let subtitle = btn.lore.as_ref().and_then(|l| {
        l.resolve(locale, default_locale)
            .iter()
            .map(|line| snap.apply(line))
            .find(|line| !line.trim().is_empty())
    });

    let mut out = match subtitle {
        Some(sub) => format!("{base_name}\n&r{sub}"),
        None => base_name,
    };

    if preview_mode {
        out.push_str(&format!("\n&d[{}] p:{}", btn.id, btn.priority));
    }

    out
}
