use std::collections::HashMap;
use std::sync::Arc;

use exa_core::ipc_bus::{ExaIpcRouter, IpcRequest};
use exa_core::uuid::ExaUuid;
use pumpkin_plugin_api::scheduler;
use serde::{Deserialize, Serialize};

use crate::commands::{log_validation_report, sync_dynamic_open_commands};
use crate::config::seed_defaults_if_needed;
use crate::menu_gui::{ExaMenusState, OpenMenuOptions, open_menu, reopen_active_menus_after_reload};
use crate::server_links::apply_server_links_all;

/// Входящий IPC v2 запрос `menus.open` для сторонних плагинов `Exa*`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenMenuIpcReq {
    pub player: ExaUuid,
    pub menu_id: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub locals: HashMap<String, String>,
}

impl IpcRequest for OpenMenuIpcReq {
    const OP: &'static str = "menus.open";
    type Response = bool;
}

/// Входящий IPC v2 запрос `menus.reload` для горячей перезагрузки каталога меню.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReloadMenusIpcReq {}

/// Ответ на IPC v2 запрос `menus.reload`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReloadMenusIpcResp {
    pub menus: usize,
    pub templates: usize,
    pub errors: usize,
    pub warnings: usize,
}

impl IpcRequest for ReloadMenusIpcReq {
    const OP: &'static str = "menus.reload";
    type Response = ReloadMenusIpcResp;
}

/// Собирает IPC v2 роутер `ExaMenus` (`menus.open`, `menus.reload`).
#[must_use]
pub fn build_ipc_router(state: Arc<ExaMenusState>) -> Arc<ExaIpcRouter> {
    let router = ExaIpcRouter::new();

    let st_open = Arc::clone(&state);
    router.register_typed::<OpenMenuIpcReq, _, _>(move |_sender, req| {
        let st = Arc::clone(&st_open);
        async move {
            let menu_id = req.menu_id.trim().to_owned();
            if st.registry.get_menu(&menu_id).is_none() {
                return Ok(false);
            }
            let player_uuid = req.player;
            let opts = OpenMenuOptions {
                args: req.args,
                locals: req.locals,
                ..OpenMenuOptions::default()
            };
            let _ = scheduler::schedule_delayed_task(1, move |server| async move {
                if let Some(player) = server.get_player_by_uuid(player_uuid.to_wit()) {
                    let _ = open_menu(&st, &server, &player, &menu_id, opts).await;
                }
            });
            Ok(true)
        }
    });

    let st_reload = Arc::clone(&state);
    router.register_typed::<ReloadMenusIpcReq, _, _>(move |_sender, _req| {
        let st = Arc::clone(&st_reload);
        async move {
            let _ = st.app.config.reload();
            st.refresh_cached_config();
            let cfg = st.config();
            st.app.i18n.set_default_locale(&cfg.general.default_language);
            st.app.i18n.reload();
            st.button_cooldowns
                .set_persist_min_secs(cfg.general.persist_cooldowns_min_secs);
            seed_defaults_if_needed(&st.app.fs, &cfg);
            st.rebuild_placeholders();
            let report = st.registry.reload(&st.app.fs, &cfg);
            log_validation_report(&report);
            sync_dynamic_open_commands(&st).await;

            let st_post = Arc::clone(&st);
            let _ = scheduler::schedule_delayed_task(1, move |server| async move {
                let _ = apply_server_links_all(&st_post, &server).await;
                reopen_active_menus_after_reload(&st_post, &server).await;
            });

            Ok(ReloadMenusIpcResp {
                menus: report.menus_loaded,
                templates: report.templates_loaded,
                errors: report.error_count(),
                warnings: report.warning_count(),
            })
        }
    });

    Arc::new(router)
}
