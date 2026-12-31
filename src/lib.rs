#![forbid(unsafe_code)]

mod actions;
mod bedrock_forms;
mod commands;
mod conditions;
mod config;
mod cooldown_store;
mod eco_ipc;
mod editor_gui;
mod ipc;
mod java_dialogs;
mod locales;
mod menu_gui;
mod registry;
mod schema;
mod server_links;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use exa_core::cooldown::CooldownMap;
use exa_core::forms::FormManager;
use exa_core::ipc_bus::ExaIpcRouter;
use exa_core::pdc::ExaPdc;
use exa_core::prelude::*;
use pumpkin_plugin_api::events::{
    EventHandler, EventPriority, EventRef, PlayerCommandPreprocessEvent, PlayerInteractEvent,
    PlayerJoinEvent, PlayerLeaveEvent,
};
use pumpkin_plugin_api::host::event::InteractAction;
use pumpkin_plugin_api::ipc::{IpcMessage, PluginId};
use pumpkin_plugin_api::permission::PermissionLevel;
use pumpkin_plugin_api::permissions::{FS_READ_DATA, FS_WRITE_DATA};
use pumpkin_plugin_api::{Context, Plugin, PluginMetadata, Server, register_plugin};

use crate::commands::{
    OpenCommandPreprocessHandler, log_validation_report, register_all_commands,
};
use crate::config::{ExaMenusConfig, seed_defaults_if_needed};
use crate::cooldown_store::ButtonCooldownStore;
use crate::ipc::build_ipc_router;
use crate::java_dialogs::DialogManager;
use crate::locales::{EN_US, RU_RU};
use crate::menu_gui::{
    ExaMenusState, OpenMenuOptions, OpenMenuStatus, build_placeholder_engine, open_menu,
};
use crate::registry::MenuRegistry;
use crate::server_links::ServerLinksJoinHandler;

const META: ExaMeta = ExaMeta {
    name: "ExaMenus",
    version: env!("CARGO_PKG_VERSION"),
};

/// Ключ PDC на предмете, выданном через `/em giveitem <menu>`.
pub const PDC_OPEN_MENU_KEY: &str = "menu_id";

pub struct ExaMenusPlugin {
    state: OnceLock<Arc<ExaMenusState>>,
    ipc_router: OnceLock<Arc<ExaIpcRouter>>,
}

impl Plugin for ExaMenusPlugin {
    fn new() -> Self {
        Self {
            state: OnceLock::new(),
            ipc_router: OnceLock::new(),
        }
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: META.name.into(),
            version: META.version.into(),
            authors: vec![
                "Exa Ecosystem".into(),
                "distrector".into(),
                "zhevonez".into(),
                "kaizu".into(),
            ],
            description: "Declarative JSONC menu engine with Chest GUIs, Bedrock Forms, Java 1.21.6+ Dialogs, Server Links, pagination, in-game editor, animations, prompts, cooldowns, item openers & ExaEconomy IPC for Pumpkin MC".into(),
            dependencies: Vec::new(),
            permissions: vec![FS_READ_DATA.into(), FS_WRITE_DATA.into()],
        }
    }

    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        let context = Arc::new(context);
        let perms = PermRegistry::new(META.name);

        let app = ExaAppBuilder::<ExaMenusConfig>::new(META, |c| c.general.default_language.clone())
            .root_command("examenus")
            .theme(ExaTheme::pumpkin())
            .info(
                "Declarative JSONC GUI, Bedrock Forms & Java Dialogs menu engine for Pumpkin MC",
                "Exa Ecosystem, distrector, zhevonez, kaizu",
            )
            .locales(&[("en_us", EN_US), ("ru_ru", RU_RU)])
            .prefix_from_config(|c| c.general.prefix.clone())
            .permissions([
                perms
                    .builder("use")
                    .description("Open menus via /menu, /em dialog, /em links, open_items and open_commands")
                    .default_allow(),
                perms
                    .builder("open")
                    .description("Open menus via /em open <menu>")
                    .default_allow(),
                perms
                    .builder("admin")
                    .description("Reload, validate, preview, edit, create, clone, giveitem menus and manage Server Links")
                    .default_op(PermissionLevel::Two),
            ])
            .with_gui()
            .init(&context)
            .map_err(|e| format!("failed to initialize ExaApp: {e}"))?;

        let cfg = Arc::new(app.config.read(Clone::clone));
        seed_defaults_if_needed(&app.fs, &cfg);

        let registry = Arc::new(MenuRegistry::new());
        let report = registry.reload(&app.fs, &cfg);
        log_validation_report(&report);

        let placeholders = Arc::new(build_placeholder_engine(&cfg));

        let button_cooldowns = ButtonCooldownStore::open(
            Arc::clone(&app.fs),
            cfg.general.persist_cooldowns_min_secs,
        );
        button_cooldowns.register_autosave(&app);

        let forms = FormManager::new();
        forms.register_events(&context);

        let dialogs = DialogManager::new();
        dialogs.register_events(&context);

        let state = Arc::new(ExaMenusState {
            context: Arc::clone(&context),
            app,
            cached_config: RwLock::new(cfg),
            registry,
            placeholders: RwLock::new(placeholders),
            button_cooldowns,
            non_gui_click_cooldowns: CooldownMap::new(),
            item_open_cooldowns: CooldownMap::new(),
            forms,
            dialogs,
            brigadier_commands: RwLock::new(HashSet::new()),
            nav_history: RwLock::new(HashMap::new()),
            active_gui_sessions: RwLock::new(HashMap::new()),
            click_seq: AtomicU64::new(1),
        });

        context.register_event_handler::<PlayerCommandPreprocessEvent, _>(
            OpenCommandPreprocessHandler(Arc::clone(&state)),
            EventPriority::Normal,
            true,
        );
        context.register_event_handler::<PlayerJoinEvent, _>(
            ServerLinksJoinHandler(Arc::clone(&state)),
            EventPriority::Normal,
            false,
        );
        context.register_event_handler::<PlayerLeaveEvent, _>(
            PlayerCleanupLeaveHandler(Arc::clone(&state)),
            EventPriority::Normal,
            false,
        );
        context.register_event_handler::<PlayerInteractEvent, _>(
            OpenItemInteractHandler(Arc::clone(&state)),
            EventPriority::Normal,
            true,
        );

        register_all_commands(Arc::clone(&state)).await;

        let router = build_ipc_router(Arc::clone(&state));
        let _ = self.ipc_router.set(router);
        let _ = self.state.set(state);
        Ok(())
    }

    async fn on_unload(&self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        if let Some(state) = self.state.get() {
            state.button_cooldowns.flush();
            state.forms.shutdown();
            state.dialogs.shutdown();
            state.app.shutdown();
        }
        Ok(())
    }

    async fn handle_ipc_message(
        &self,
        sender: PluginId,
        message: IpcMessage,
    ) -> Result<IpcMessage, String> {
        let Some(router) = self.ipc_router.get() else {
            return Err("ExaMenus IPC router not initialized".to_owned());
        };
        router.dispatch(sender, message).await
    }
}

/// Очищает эфемерные состояния игрока при выходе (`nav_history`, `active_gui_sessions`, дебаунсы)
/// и подчищает истёкшие кулдауны.
struct PlayerCleanupLeaveHandler(Arc<ExaMenusState>);

impl EventHandler<PlayerLeaveEvent> for PlayerCleanupLeaveHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        let uuid = ExaUuid::from_wit(ev.player.get_id());
        self.0.clear_player_transient_state(uuid);
        self.0.button_cooldowns.purge_expired();
    }
}

/// Открывает меню при правом клике предметом с PDC-тегом `ExaMenus:menu_id` (`/em giveitem`).
struct OpenItemInteractHandler(Arc<ExaMenusState>);

impl EventHandler<PlayerInteractEvent> for OpenItemInteractHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerInteractEvent>) {
        let Ok(mut ev) = event.get() else {
            return;
        };
        if ev.cancelled {
            return;
        }
        if !matches!(
            ev.action,
            InteractAction::RightClickAir | InteractAction::RightClickBlock
        ) {
            return;
        }

        let pinv = ev.player.get_inventory();
        let Some(hand) = pinv.get_main_hand() else {
            return;
        };

        let pdc = ExaPdc::new(META.name);
        let Some(menu_id) = pdc.get_string(&hand, PDC_OPEN_MENU_KEY).await else {
            return;
        };

        let uuid = ExaUuid::from_wit(ev.player.get_id());
        if self
            .0
            .item_open_cooldowns
            .check_and_set(uuid, Duration::from_millis(250))
            .is_err()
        {
            ev.cancelled = true;
            let _ = event.set(ev);
            return;
        }

        let base_perm = self.0.app.perms.node("use");
        if !ev.player.has_permission(base_perm).await {
            let loc = self.0.app.player_langs.resolve_for_player(&ev.player);
            let msg = self.0.app.i18n.tr(
                &loc,
                "cmd.no_menu_permission",
                &[("menu", menu_id.as_str())],
            );
            ev.player
                .send_system_message(self.0.app.prefix().legacy(&msg), false);
            ev.cancelled = true;
            let _ = event.set(ev);
            return;
        }

        match open_menu(
            &self.0,
            &server,
            &ev.player,
            &menu_id,
            OpenMenuOptions::default(),
        )
        .await
        {
            OpenMenuStatus::NotFound => {
                let loc = self.0.app.player_langs.resolve_for_player(&ev.player);
                let msg = self.0.app.i18n.tr(
                    &loc,
                    "cmd.menu_not_found",
                    &[("menu", menu_id.as_str())],
                );
                ev.player
                    .send_system_message(self.0.app.prefix().legacy(&msg), false);
            }
            OpenMenuStatus::NoPermission => {
                let loc = self.0.app.player_langs.resolve_for_player(&ev.player);
                let msg = self.0.app.i18n.tr(
                    &loc,
                    "cmd.no_menu_permission",
                    &[("menu", menu_id.as_str())],
                );
                ev.player
                    .send_system_message(self.0.app.prefix().legacy(&msg), false);
            }
            _ => {}
        }

        ev.cancelled = true;
        let _ = event.set(ev);
    }
}

register_plugin!(ExaMenusPlugin);
