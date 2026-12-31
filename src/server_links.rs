use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use exa_core::placeholders::{PlaceholderContext, extract_placeholders};
use exa_core::text::legacy;
use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::events::{EventHandler, EventRef, PlayerJoinEvent};
use pumpkin_plugin_api::player::{Player, ServerLink, ServerLinkLabel};

use crate::menu_gui::ExaMenusState;

/// Применяет настроенные в `config.json` Server Links (меню Esc в Java 1.21+) для одного игрока.
///
/// Возвращает количество отправленных ссылок.
pub async fn apply_server_links_for_player(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
) -> usize {
    // Server Links поддерживаются только в Java Edition 1.21+
    if player.as_java().is_none() {
        return 0;
    }

    let cfg = state.config();
    let links_cfg = &cfg.server_links;
    if !links_cfg.enabled {
        player.set_server_links(Vec::new());
        return 0;
    }

    let locale = state.app.player_langs.resolve_for_player(player);
    let default_locale = state.app.i18n.default_locale();

    // Собираем все плейсхолдеры из URL, прав и подписей ссылок за один батч-запрос
    let mut keys = BTreeSet::new();
    for link in &links_cfg.links {
        for k in extract_placeholders(&link.url) {
            keys.insert(k);
        }
        if let Some(ref perm) = link.permission {
            for k in extract_placeholders(perm) {
                keys.insert(k);
            }
        }
        if let Some(ref lbl) = link.label {
            for text in lbl.all_texts() {
                for k in extract_placeholders(text) {
                    keys.insert(k);
                }
            }
        }
    }

    let snapshot = if keys.is_empty() {
        exa_core::placeholders::PlaceholderSnapshot::new()
    } else {
        let engine = state.placeholder_engine();
        let locals = HashMap::new();
        let p_ctx = PlaceholderContext::for_player(player, server, &locals);
        let key_vec: Vec<String> = keys.into_iter().collect();
        engine.resolve_keys(&p_ctx, &key_vec).await
    };

    let mut out = Vec::with_capacity(links_cfg.links.len());
    for link in &links_cfg.links {
        if let Some(ref perm) = link.permission {
            let resolved_perm = snapshot.apply(perm);
            let trimmed = resolved_perm.trim();
            if !trimmed.is_empty() && !player.has_permission(trimmed.to_owned()).await {
                continue;
            }
        }

        let url = snapshot.apply(&link.url).trim().to_owned();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }

        let label = if let Some(known) = link.known {
            ServerLinkLabel::Known(known.to_known_server_link())
        } else if let Some(ref custom) = link.label {
            let text = snapshot.apply(custom.resolve(&locale, &default_locale));
            if text.trim().is_empty() {
                continue;
            }
            ServerLinkLabel::Custom(legacy(&text))
        } else {
            continue;
        };

        out.push(ServerLink { label, url });
    }

    let count = out.len();
    player.set_server_links(out);
    count
}

/// Переотправляет Server Links всем онлайн-игрокам Java Edition (например, после `/em reload`).
pub async fn apply_server_links_all(state: &Arc<ExaMenusState>, server: &Server) -> usize {
    let players = server.get_all_players();
    let mut updated = 0usize;
    for player in players {
        if player.as_java().is_some() {
            let _ = apply_server_links_for_player(state, server, &player).await;
            updated += 1;
        }
    }
    updated
}

/// Обработчик входа игрока: автоматически отправляет Server Links при `send_on_join = true`.
pub struct ServerLinksJoinHandler(pub Arc<ExaMenusState>);

impl EventHandler<PlayerJoinEvent> for ServerLinksJoinHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerJoinEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        let cfg = self.0.config();
        if !cfg.server_links.enabled || !cfg.server_links.send_on_join {
            return;
        }
        let _ = apply_server_links_for_player(&self.0, &server, &ev.player).await;
    }
}
