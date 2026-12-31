use std::collections::BTreeSet;
use std::sync::Arc;

use exa_core::gui::GuiItemSpec;
use exa_core::i18n::normalize_locale;
use exa_core::pdc::ExaPdc;
use exa_core::placeholders::PlaceholderContext;
use exa_core::prelude::*;
use pumpkin_plugin_api::command::{
    ArgumentType, Command, CommandError, CommandNode, CommandSender, CommandSuggestion,
    CommandSuggestions, StringType, SuggestionRequest,
};
use pumpkin_plugin_api::commands::CommandSuggestionHandler;
use pumpkin_plugin_api::events::{EventHandler, EventRef, PlayerCommandPreprocessEvent};
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::Server;

use crate::PDC_OPEN_MENU_KEY;
use crate::config::{ExaMenusConfig, seed_defaults_if_needed};
use crate::editor_gui::{clone_menu_file, create_new_menu, open_menu_editor};
use crate::menu_gui::{
    ExaMenusState, OpenMenuOptions, OpenMenuStatus, build_button_item_spec, open_menu,
    reopen_active_menus_after_reload,
};
use crate::registry::{IssueSeverity, MenuRegistry, ValidationReport};
use crate::schema::{MenuRenderMode, MenuScreenSize};
use crate::server_links::{apply_server_links_all, apply_server_links_for_player};

const MAX_CHAT_DIAGNOSTICS: usize = 20;
const PRESET_LOCALES: &[&str] = &["ru_ru", "en_us", "uk_ua", "de_de", "es_es", "fr_fr", "zh_cn"];
const MENU_SIZES: &[&str] = &[
    "9x1", "9x2", "9x3", "9x4", "9x5", "9x6", "hopper", "3x3", "shulker",
];
const RESERVED_COMMANDS: &[&str] = &["examenus", "em", "menu"];

fn sender_locale(app: &ExaApp<ExaMenusConfig>, sender: &CommandSender) -> String {
    match sender.as_player() {
        Some(p) => app.player_langs.resolve_for_player(&p),
        None => app.i18n.default_locale(),
    }
}

/// Автодополнение ID загруженных меню для `/menu <id>`, `/em open <id>`, `/em preview <id>`,
/// `/em edit <id>`, `/em clone <id>` и `/em giveitem <id>`.
struct MenuIdSuggest(Arc<MenuRegistry>);

impl CommandSuggestionHandler for MenuIdSuggest {
    async fn suggest(
        &self,
        _sender: CommandSender,
        _server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let pfx = request.remaining.trim().to_ascii_lowercase();
        let values = self
            .0
            .list_menu_ids()
            .into_iter()
            .filter(|id| id.to_ascii_lowercase().starts_with(&pfx))
            .map(|value| CommandSuggestion {
                value,
                tooltip: None,
            })
            .collect();
        CommandSuggestions {
            start: request.start,
            length: request.remaining.len() as u32,
            values,
        }
    }
}

/// Автодополнение локалей для `/em preview <menu> [locale]`.
struct LocaleSuggest(Arc<ExaMenusState>);

impl CommandSuggestionHandler for LocaleSuggest {
    async fn suggest(
        &self,
        _sender: CommandSender,
        _server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let pfx = request.remaining.trim().to_ascii_lowercase();
        let mut set: BTreeSet<String> = self
            .0
            .app
            .i18n
            .available_locales()
            .into_iter()
            .collect();
        for preset in PRESET_LOCALES {
            set.insert((*preset).to_owned());
        }

        let values = set
            .into_iter()
            .filter(|loc| loc.to_ascii_lowercase().starts_with(&pfx))
            .map(|value| CommandSuggestion {
                value,
                tooltip: None,
            })
            .collect();
        CommandSuggestions {
            start: request.start,
            length: request.remaining.len() as u32,
            values,
        }
    }
}

/// Автодополнение локалей для `/em lang [auto|code]`.
struct LangChoiceSuggest(Arc<ExaMenusState>);

impl CommandSuggestionHandler for LangChoiceSuggest {
    async fn suggest(
        &self,
        _sender: CommandSender,
        _server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let pfx = request.remaining.trim().to_ascii_lowercase();
        let mut values = Vec::new();
        if "auto".starts_with(&pfx) {
            values.push(CommandSuggestion {
                value: "auto".to_owned(),
                tooltip: None,
            });
        }
        for loc in self.0.app.i18n.available_locales() {
            if loc.to_ascii_lowercase().starts_with(&pfx) {
                values.push(CommandSuggestion {
                    value: loc,
                    tooltip: None,
                });
            }
        }
        CommandSuggestions {
            start: request.start,
            length: request.remaining.len() as u32,
            values,
        }
    }
}

/// Автодополнение размеров контейнера для `/em create <id> [size]`.
struct SizeSuggest;

impl CommandSuggestionHandler for SizeSuggest {
    async fn suggest(
        &self,
        _sender: CommandSender,
        _server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let pfx = request.remaining.trim().to_ascii_lowercase();
        let values = MENU_SIZES
            .iter()
            .filter(|s| s.starts_with(&pfx))
            .map(|&value| CommandSuggestion {
                value: value.to_owned(),
                tooltip: None,
            })
            .collect();
        CommandSuggestions {
            start: request.start,
            length: request.remaining.len() as u32,
            values,
        }
    }
}

/// Синхронизирует все новые `open_command` из каталога меню в Brigadier (автодополнение в чате).
/// Безопасно вызывать при старте, после `/em reload`, `/em create`, `/em clone`, сохранения в `/em edit` и IPC `menus.reload`.
pub async fn sync_dynamic_open_commands(state: &Arc<ExaMenusState>) {
    let greedy_arg = ArgumentType::String(StringType::Greedy);
    let mut newly_registered = 0usize;

    for cmd_name in state.registry.list_open_commands() {
        let norm = cmd_name.trim().trim_start_matches('/').to_ascii_lowercase();
        if norm.is_empty()
            || RESERVED_COMMANDS.contains(&norm.as_str())
            || state.is_brigadier_command(&norm)
        {
            continue;
        }

        let cmd_no_args = norm.clone();
        let cmd_with_args = norm.clone();
        let dynamic_cmd = Command::new(
            std::slice::from_ref(&norm),
            "ExaMenus shortcut command",
        )
        .execute(cmd_fn(
            Arc::clone(state),
            move |st, sender, server, _args| {
                let cmd_key = cmd_no_args.clone();
                async move {
                    handle_shortcut_command(&st, &sender, &server, &cmd_key, Vec::new()).await
                }
            },
        ))
        .then(
            CommandNode::argument("args", &greedy_arg).execute(cmd_fn(
                Arc::clone(state),
                move |st, sender, server, args| {
                    let cmd_key = cmd_with_args.clone();
                    async move {
                        let menu_args = get_arg_str(&args, "args")
                            .map(|s| split_cli_args(&s))
                            .unwrap_or_default();
                        handle_shortcut_command(&st, &sender, &server, &cmd_key, menu_args).await
                    }
                },
            )),
        );

        state
            .app
            .register_command(&state.context, dynamic_cmd, "use")
            .await;
        state.mark_brigadier_command(norm);
        newly_registered += 1;
    }

    if newly_registered > 0 {
        tracing::debug!(
            count = newly_registered,
            "Synced new dynamic open_command(s) into Brigadier"
        );
    }
}

/// Регистрирует `/examenus` (`/em`), `/menu <id> [args...]` и все `open_command` в Brigadier.
pub async fn register_all_commands(state: Arc<ExaMenusState>) {
    let menu_suggest = MenuIdSuggest(Arc::clone(&state.registry));
    let player_suggest = ExaPlayerSuggest::new(None);
    let greedy_arg = ArgumentType::String(StringType::Greedy);

    let help_entries = vec![
        HelpEntry::new("/menu <id> [args...]", "Open a menu by its ID")
            .desc_key("help.menu")
            .perm("use"),
        HelpEntry::new("/em open <menu> [player] [args...]", "Open a menu")
            .desc_key("help.open")
            .perm("open"),
        HelpEntry::new("/em dialog <menu>", "Open a menu as a Java 1.21.6+ Dialog")
            .desc_key("help.dialog")
            .perm("use"),
        HelpEntry::new("/em preview <menu> [locale]", "Preview a menu safely")
            .desc_key("help.preview")
            .perm("admin"),
        HelpEntry::new("/em edit <menu>", "Open in-game visual menu editor")
            .desc_key("help.edit")
            .perm("admin"),
        HelpEntry::new("/em create <id> [size]", "Create a new menu & open editor")
            .desc_key("help.create")
            .perm("admin"),
        HelpEntry::new("/em clone <source> <new_id>", "Clone an existing menu")
            .desc_key("cmd.help_clone")
            .perm("admin"),
        HelpEntry::new("/em giveitem <menu> [player]", "Give a PDC menu-opener item")
            .desc_key("cmd.help_giveitem")
            .perm("admin"),
        HelpEntry::new("/em links [player|all]", "Refresh Esc Server Links")
            .desc_key("help.links")
            .perm("use"),
        HelpEntry::new("/em list", "List loaded menus")
            .desc_key("help.list")
            .perm("use"),
        HelpEntry::new("/em validate", "Validate menu configs")
            .desc_key("help.validate")
            .perm("admin"),
        HelpEntry::new("/em reload", "Reload config, templates, links and menus")
            .desc_key("help.reload")
            .perm("admin"),
        HelpEntry::new("/em style [theme|prefix]", "Switch theme or prefix style")
            .desc_key("help.style")
            .perm("admin"),
        HelpEntry::new("/em lang [auto|code]", "Switch language").desc_key("help.lang"),
        HelpEntry::new("/em about", "Plugin information").desc_key("help.about"),
    ];

    // 1. Корневая команда `/examenus` (`/em`)
    let root = Command::new(
        &["examenus".into(), "em".into()],
        "ExaMenus management command",
    )
    .execute(cmd_fn(
        Arc::clone(&state),
        |st, sender, _server, _args| async move {
            let loc = sender_locale(&st.app, &sender);
            let list_msg = st.app.i18n.tr(
                &loc,
                "cmd.list_header",
                &[("count", &st.registry.list_menu_ids().len().to_string())],
            );
            send_reply(&sender, st.app.prefix().legacy(&list_msg));
            send_reply(
                &sender,
                legacy("&7Use &e/em help &7for commands, &e/em list &7or &e/menu <id>&7."),
            );
            Ok(1)
        },
    ))
    .then(state.app.kit.about_node("about"))
    .then(state.app.kit.help_node("help", help_entries))
    .then(state.app.kit.style_node("style", "admin"))
    .then(
        CommandNode::literal("lang")
            .execute(cmd_fn(
                Arc::clone(&state),
                |st, sender, _server, _args| async move {
                    handle_lang_command(&st, &sender, None).await
                },
            ))
            .then(
                CommandNode::argument("locale", &ArgumentType::String(StringType::SingleWord))
                    .suggest(LangChoiceSuggest(Arc::clone(&state)))
                    .execute(cmd_fn(
                        Arc::clone(&state),
                        |st, sender, server, args| async move {
                            let chosen = get_arg_str(&args, "locale").unwrap_or_default();
                            handle_lang_command(&st, &sender, Some((&server, chosen))).await
                        },
                    )),
            ),
    )
    .then(
        CommandNode::literal("open").then(
            CommandNode::argument("menu", &ArgumentType::String(StringType::SingleWord))
                .suggest(MenuIdSuggest(Arc::clone(&state.registry)))
                .execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "open").await?;
                        let loc = sender_locale(&st.app, &sender);
                        let pfx = st.app.prefix();
                        let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                        let player = require_player(&sender, &players_only, Some(&pfx))?;
                        let Some(menu_id) = get_arg_str(&args, "menu") else {
                            return Err(CommandError::InvalidConsumption(Some("menu".into())));
                        };
                        handle_open_for_self(&st, &server, &player, &menu_id, Vec::new()).await;
                        Ok(1)
                    },
                ))
                .then(
                    CommandNode::argument("player", &ArgumentType::String(StringType::SingleWord))
                        .suggest(player_suggest)
                        .execute(cmd_fn(
                            Arc::clone(&state),
                            |st, sender, server, args| async move {
                                require_perm(&sender, st.app.perms, "admin").await?;
                                let Some(menu_id) = get_arg_str(&args, "menu") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "menu".into(),
                                    )));
                                };
                                let Some(target_name) = get_arg_str(&args, "player") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "player".into(),
                                    )));
                                };
                                handle_open_for_other(
                                    &st,
                                    &sender,
                                    &server,
                                    &menu_id,
                                    &target_name,
                                    Vec::new(),
                                )
                                .await
                            },
                        ))
                        .then(
                            CommandNode::argument("args", &greedy_arg).execute(cmd_fn(
                                Arc::clone(&state),
                                |st, sender, server, args| async move {
                                    require_perm(&sender, st.app.perms, "admin").await?;
                                    let Some(menu_id) = get_arg_str(&args, "menu") else {
                                        return Err(CommandError::InvalidConsumption(Some(
                                            "menu".into(),
                                        )));
                                    };
                                    let Some(target_name) = get_arg_str(&args, "player") else {
                                        return Err(CommandError::InvalidConsumption(Some(
                                            "player".into(),
                                        )));
                                    };
                                    let extra_args = get_arg_str(&args, "args")
                                        .map(|s| split_cli_args(&s))
                                        .unwrap_or_default();
                                    handle_open_for_other(
                                        &st,
                                        &sender,
                                        &server,
                                        &menu_id,
                                        &target_name,
                                        extra_args,
                                    )
                                    .await
                                },
                            )),
                        ),
                ),
        ),
    )
    .then(
        CommandNode::literal("preview").then(
            CommandNode::argument("menu", &ArgumentType::String(StringType::SingleWord))
                .suggest(MenuIdSuggest(Arc::clone(&state.registry)))
                .execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "admin").await?;
                        let loc = sender_locale(&st.app, &sender);
                        let pfx = st.app.prefix();
                        let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                        let player = require_player(&sender, &players_only, Some(&pfx))?;
                        let Some(menu_id) = get_arg_str(&args, "menu") else {
                            return Err(CommandError::InvalidConsumption(Some("menu".into())));
                        };
                        handle_preview(&st, &server, &player, &menu_id, None).await;
                        Ok(1)
                    },
                ))
                .then(
                    CommandNode::argument("locale", &ArgumentType::String(StringType::SingleWord))
                        .suggest(LocaleSuggest(Arc::clone(&state)))
                        .execute(cmd_fn(
                            Arc::clone(&state),
                            |st, sender, server, args| async move {
                                require_perm(&sender, st.app.perms, "admin").await?;
                                let loc = sender_locale(&st.app, &sender);
                                let pfx = st.app.prefix();
                                let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                                let player = require_player(&sender, &players_only, Some(&pfx))?;
                                let Some(menu_id) = get_arg_str(&args, "menu") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "menu".into(),
                                    )));
                                };
                                let locale_override =
                                    get_arg_str(&args, "locale").map(|l| normalize_locale(&l));
                                handle_preview(&st, &server, &player, &menu_id, locale_override)
                                    .await;
                                Ok(1)
                            },
                        )),
                ),
        ),
    )
    .then(
        CommandNode::literal("dialog").then(
            CommandNode::argument("menu", &ArgumentType::String(StringType::SingleWord))
                .suggest(MenuIdSuggest(Arc::clone(&state.registry)))
                .execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "use").await?;
                        let loc = sender_locale(&st.app, &sender);
                        let pfx = st.app.prefix();
                        let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                        let player = require_player(&sender, &players_only, Some(&pfx))?;
                        let Some(menu_id) = get_arg_str(&args, "menu") else {
                            return Err(CommandError::InvalidConsumption(Some("menu".into())));
                        };
                        let opts = OpenMenuOptions::default().with_render(MenuRenderMode::JavaDialog);
                        match open_menu(&st, &server, &player, &menu_id, opts).await {
                            OpenMenuStatus::NotFound => {
                                let msg = st.app.i18n.tr(
                                    &loc,
                                    "cmd.menu_not_found",
                                    &[("menu", menu_id.as_str())],
                                );
                                player.send_system_message(pfx.legacy(&msg), false);
                            }
                            OpenMenuStatus::NoPermission => {
                                let msg = st.app.i18n.tr(
                                    &loc,
                                    "cmd.no_menu_permission",
                                    &[("menu", menu_id.as_str())],
                                );
                                player.send_system_message(pfx.legacy(&msg), false);
                            }
                            OpenMenuStatus::MissingArgs { usage } => {
                                let msg = st.app.i18n.tr(
                                    &loc,
                                    "cmd.missing_args",
                                    &[("menu", menu_id.as_str()), ("usage", usage.as_str())],
                                );
                                player.send_system_message(pfx.legacy(&msg), false);
                            }
                            _ => {}
                        }
                        Ok(1)
                    },
                )),
        ),
    )
    .then(
        CommandNode::literal("edit").then(
            CommandNode::argument("menu", &ArgumentType::String(StringType::SingleWord))
                .suggest(MenuIdSuggest(Arc::clone(&state.registry)))
                .execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "admin").await?;
                        let loc = sender_locale(&st.app, &sender);
                        let pfx = st.app.prefix();
                        let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                        let player = require_player(&sender, &players_only, Some(&pfx))?;
                        let Some(menu_id) = get_arg_str(&args, "menu") else {
                            return Err(CommandError::InvalidConsumption(Some("menu".into())));
                        };
                        if let Err(err) = open_menu_editor(&st, &server, &player, &menu_id).await {
                            let msg = st.app.i18n.tr(&loc, "editor.error", &[("error", &err)]);
                            player.send_system_message(pfx.legacy(&msg), false);
                            return Ok(0);
                        }
                        Ok(1)
                    },
                )),
        ),
    )
    .then(
        CommandNode::literal("create").then(
            CommandNode::argument("id", &ArgumentType::String(StringType::SingleWord))
                .execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "admin").await?;
                        let Some(menu_id) = get_arg_str(&args, "id") else {
                            return Err(CommandError::InvalidConsumption(Some("id".into())));
                        };
                        handle_create_menu(&st, &sender, &server, &menu_id, MenuScreenSize::Generic9x3).await
                    },
                ))
                .then(
                    CommandNode::argument("size", &ArgumentType::String(StringType::SingleWord))
                        .suggest(SizeSuggest)
                        .execute(cmd_fn(
                            Arc::clone(&state),
                            |st, sender, server, args| async move {
                                require_perm(&sender, st.app.perms, "admin").await?;
                                let Some(menu_id) = get_arg_str(&args, "id") else {
                                    return Err(CommandError::InvalidConsumption(Some("id".into())));
                                };
                                let size_raw = get_arg_str(&args, "size").unwrap_or_default();
                                let Some(size) = MenuScreenSize::parse_str(&size_raw) else {
                                    let loc = sender_locale(&st.app, &sender);
                                    let err = format!(
                                        "Invalid size '{size_raw}' (use 9x1..9x6, hopper, 3x3, shulker)"
                                    );
                                    let msg = st.app.i18n.tr(&loc, "editor.error", &[("error", &err)]);
                                    send_reply(&sender, st.app.prefix().legacy(&msg));
                                    return Ok(0);
                                };
                                handle_create_menu(&st, &sender, &server, &menu_id, size).await
                            },
                        )),
                ),
        ),
    )
    .then(
        CommandNode::literal("clone").then(
            CommandNode::argument("source", &ArgumentType::String(StringType::SingleWord))
                .suggest(MenuIdSuggest(Arc::clone(&state.registry)))
                .then(
                    CommandNode::argument("new_id", &ArgumentType::String(StringType::SingleWord))
                        .execute(cmd_fn(
                            Arc::clone(&state),
                            |st, sender, _server, args| async move {
                                require_perm(&sender, st.app.perms, "admin").await?;
                                let Some(source_id) = get_arg_str(&args, "source") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "source".into(),
                                    )));
                                };
                                let Some(new_id) = get_arg_str(&args, "new_id") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "new_id".into(),
                                    )));
                                };
                                handle_clone_menu(&st, &sender, &source_id, &new_id).await
                            },
                        )),
                ),
        ),
    )
    .then(
        CommandNode::literal("giveitem").then(
            CommandNode::argument("menu", &ArgumentType::String(StringType::SingleWord))
                .suggest(MenuIdSuggest(Arc::clone(&state.registry)))
                .execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "admin").await?;
                        let Some(menu_id) = get_arg_str(&args, "menu") else {
                            return Err(CommandError::InvalidConsumption(Some("menu".into())));
                        };
                        handle_giveitem(&st, &sender, &server, &menu_id, None).await
                    },
                ))
                .then(
                    CommandNode::argument("player", &ArgumentType::String(StringType::SingleWord))
                        .suggest(ExaPlayerSuggest::new(None))
                        .execute(cmd_fn(
                            Arc::clone(&state),
                            |st, sender, server, args| async move {
                                require_perm(&sender, st.app.perms, "admin").await?;
                                let Some(menu_id) = get_arg_str(&args, "menu") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "menu".into(),
                                    )));
                                };
                                let Some(target_name) = get_arg_str(&args, "player") else {
                                    return Err(CommandError::InvalidConsumption(Some(
                                        "player".into(),
                                    )));
                                };
                                handle_giveitem(&st, &sender, &server, &menu_id, Some(&target_name))
                                    .await
                            },
                        )),
                ),
        ),
    )
    .then(
        CommandNode::literal("links")
            .execute(cmd_fn(
                Arc::clone(&state),
                |st, sender, server, _args| async move {
                    require_perm(&sender, st.app.perms, "use").await?;
                    let loc = sender_locale(&st.app, &sender);
                    let pfx = st.app.prefix();
                    let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                    let player = require_player(&sender, &players_only, Some(&pfx))?;
                    let count = apply_server_links_for_player(&st, &server, &player).await;
                    let count_s = count.to_string();
                    let msg = st
                        .app
                        .i18n
                        .tr(&loc, "links.sent_self", &[("count", count_s.as_str())]);
                    player.send_system_message(pfx.legacy(&msg), false);
                    Ok(1)
                },
            ))
            .then(CommandNode::literal("all").execute(cmd_fn(
                Arc::clone(&state),
                |st, sender, server, _args| async move {
                    require_perm(&sender, st.app.perms, "admin").await?;
                    let loc = sender_locale(&st.app, &sender);
                    let count = apply_server_links_all(&st, &server).await;
                    let count_s = count.to_string();
                    let msg = st
                        .app
                        .i18n
                        .tr(&loc, "links.sent_all", &[("count", count_s.as_str())]);
                    send_reply(&sender, st.app.prefix().legacy(&msg));
                    Ok(1)
                },
            )))
            .then(
                CommandNode::argument("player", &ArgumentType::String(StringType::SingleWord))
                    .suggest(ExaPlayerSuggest::new(None))
                    .execute(cmd_fn(
                        Arc::clone(&state),
                        |st, sender, server, args| async move {
                            require_perm(&sender, st.app.perms, "admin").await?;
                            let loc = sender_locale(&st.app, &sender);
                            let pfx = st.app.prefix();
                            let Some(target_name) = get_arg_str(&args, "player") else {
                                return Err(CommandError::InvalidConsumption(Some("player".into())));
                            };
                            let Some(target) = server.get_player_by_name(&target_name) else {
                                let msg = st.app.i18n.tr(
                                    &loc,
                                    "cmd.player_not_found",
                                    &[("player", target_name.as_str())],
                                );
                                send_reply(&sender, pfx.legacy(&msg));
                                return Ok(0);
                            };
                            let count = apply_server_links_for_player(&st, &server, &target).await;
                            let count_s = count.to_string();
                            let display_name = target.get_name();
                            let msg = st.app.i18n.tr(
                                &loc,
                                "links.sent_other",
                                &[
                                    ("player", display_name.as_str()),
                                    ("count", count_s.as_str()),
                                ],
                            );
                            send_reply(&sender, pfx.legacy(&msg));
                            Ok(1)
                        },
                    )),
            ),
    )
    .then(CommandNode::literal("list").execute(cmd_fn(
        Arc::clone(&state),
        |st, sender, _server, _args| async move {
            require_perm(&sender, st.app.perms, "use").await?;
            let loc = sender_locale(&st.app, &sender);
            let def_loc = st.app.i18n.default_locale();
            let pfx = st.app.prefix();
            let menus = st.registry.list_menus();
            if menus.is_empty() {
                let msg = st.app.i18n.tr(&loc, "cmd.list_empty", &[]);
                send_reply(&sender, pfx.legacy(&msg));
                return Ok(1);
            }
            let header = st.app.i18n.tr(
                &loc,
                "cmd.list_header",
                &[("count", &menus.len().to_string())],
            );
            send_reply(&sender, pfx.legacy(&header));
            for menu in menus {
                let cmds = if menu.open_commands.is_empty() {
                    String::new()
                } else {
                    let joined = menu
                        .open_commands
                        .iter()
                        .map(|c| format!("/{c}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" &8[&b{joined}&8]")
                };
                let title = menu.title.resolve(&loc, &def_loc);
                let line = st.app.i18n.tr(
                    &loc,
                    "cmd.list_entry",
                    &[
                        ("id", menu.id.as_str()),
                        ("size", menu.size.label()),
                        ("title", title),
                        ("commands", cmds.as_str()),
                    ],
                );
                let comp = clickable_command(
                    &line,
                    &format!("/menu {}", menu.id),
                    false,
                    Some(&format!("&7Click to open &e{}", menu.id)),
                );
                send_reply(&sender, comp);
            }
            Ok(1)
        },
    )))
    .then(CommandNode::literal("validate").execute(cmd_fn(
        Arc::clone(&state),
        |st, sender, _server, _args| async move {
            require_perm(&sender, st.app.perms, "admin").await?;
            let loc = sender_locale(&st.app, &sender);
            let cfg = st.config();
            let report = st.registry.reload(&st.app.fs, &cfg);
            send_validation_report(&st.app, &sender, &loc, &report);
            Ok(1)
        },
    )))
    .then(CommandNode::literal("reload").execute(cmd_fn(
        Arc::clone(&state),
        |st, sender, server, _args| async move {
            require_perm(&sender, st.app.perms, "admin").await?;
            let loc = sender_locale(&st.app, &sender);
            let pfx = st.app.prefix();

            if let Err(err) = st.app.config.reload() {
                send_reply(
                    &sender,
                    pfx.legacy(&format!("&cFailed to reload config.json: &7{err}")),
                );
                return Ok(0);
            }

            st.refresh_cached_config();
            let cfg = st.config();
            st.button_cooldowns
                .set_persist_min_secs(cfg.general.persist_cooldowns_min_secs);
            st.app.i18n.set_default_locale(&cfg.general.default_language);
            st.app.i18n.reload();
            st.app
                .kit
                .set_custom_prefix(ExaPrefix::from_legacy(cfg.general.prefix.clone()));

            seed_defaults_if_needed(&st.app.fs, &cfg);
            st.rebuild_placeholders();
            let report = st.registry.reload(&st.app.fs, &cfg);
            log_validation_report(&report);
            sync_dynamic_open_commands(&st).await;
            let _ = apply_server_links_all(&st, &server).await;
            reopen_active_menus_after_reload(&st, &server).await;

            let templates_s = report.templates_loaded.to_string();
            let menus_s = report.menus_loaded.to_string();
            if report.is_clean() {
                let msg = st.app.i18n.tr(
                    &loc,
                    "cmd.reload_ok",
                    &[("templates", &templates_s), ("menus", &menus_s)],
                );
                send_reply(&sender, st.app.prefix().legacy(&msg));
            } else {
                let errs_s = report.error_count().to_string();
                let warns_s = report.warning_count().to_string();
                let msg = st.app.i18n.tr(
                    &loc,
                    "cmd.reload_with_issues",
                    &[
                        ("templates", &templates_s),
                        ("menus", &menus_s),
                        ("errors", &errs_s),
                        ("warnings", &warns_s),
                    ],
                );
                send_reply(&sender, st.app.prefix().legacy(&msg));
            }
            Ok(1)
        },
    )));
    state.app.register_command(&state.context, root, "use").await;

    // 2. Команда `/menu <id> [args...]` с автодополнением
    let menu_cmd = Command::new(&["menu".into()], "Open a configured ExaMenus screen").then(
        CommandNode::argument("id", &ArgumentType::String(StringType::SingleWord))
            .suggest(menu_suggest)
            .execute(cmd_fn(
                Arc::clone(&state),
                |st, sender, server, args| async move {
                    require_perm(&sender, st.app.perms, "use").await?;
                    let loc = sender_locale(&st.app, &sender);
                    let pfx = st.app.prefix();
                    let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                    let player = require_player(&sender, &players_only, Some(&pfx))?;
                    let Some(menu_id) = get_arg_str(&args, "id") else {
                        return Err(CommandError::InvalidConsumption(Some("id".into())));
                    };
                    handle_open_for_self(&st, &server, &player, &menu_id, Vec::new()).await;
                    Ok(1)
                },
            ))
            .then(
                CommandNode::argument("args", &greedy_arg).execute(cmd_fn(
                    Arc::clone(&state),
                    |st, sender, server, args| async move {
                        require_perm(&sender, st.app.perms, "use").await?;
                        let loc = sender_locale(&st.app, &sender);
                        let pfx = st.app.prefix();
                        let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
                        let player = require_player(&sender, &players_only, Some(&pfx))?;
                        let Some(menu_id) = get_arg_str(&args, "id") else {
                            return Err(CommandError::InvalidConsumption(Some("id".into())));
                        };
                        let menu_args = get_arg_str(&args, "args")
                            .map(|s| split_cli_args(&s))
                            .unwrap_or_default();
                        handle_open_for_self(&st, &server, &player, &menu_id, menu_args).await;
                        Ok(1)
                    },
                )),
            ),
    );
    state
        .app
        .register_command(&state.context, menu_cmd, "use")
        .await;

    // 3. Регистрация всех `open_command` в Brigadier
    sync_dynamic_open_commands(&state).await;
}

async fn handle_lang_command(
    st: &Arc<ExaMenusState>,
    sender: &CommandSender,
    change: Option<(&Server, String)>,
) -> Result<i32, CommandError> {
    let loc = sender_locale(&st.app, sender);
    let pfx = st.app.prefix();
    let theme = st.app.theme();
    let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
    let player = require_player(sender, &players_only, Some(&pfx))?;
    let uuid = ExaUuid::from_wit(player.get_id());

    let Some((server, chosen)) = change else {
        let current = st
            .app
            .player_langs
            .get_override(uuid)
            .unwrap_or_else(|| "auto".to_owned());

        let mut msg_comp = pfx.legacy(&format!(
            "{}Language ({}{current}{}): ",
            theme.text, theme.secondary, theme.text
        ));
        msg_comp = msg_comp.add_child(clickable_command(
            &format!(
                "{}[auto]",
                if current == "auto" {
                    &theme.success
                } else {
                    &theme.primary
                }
            ),
            "/em lang auto",
            false,
            Some(&format!("{}Use client language", theme.text)),
        ));
        for code in st.app.i18n.available_locales() {
            let color = if current == code {
                &theme.success
            } else {
                &theme.primary
            };
            msg_comp = msg_comp
                .add_child(legacy(" "))
                .add_child(clickable_command(
                    &format!("{color}[{code}]"),
                    &format!("/em lang {code}"),
                    false,
                    Some(&format!("{}Click to select {code}", theme.text)),
                ));
        }
        send_reply(sender, msg_comp);
        return Ok(1);
    };

    let norm = normalize_locale(&chosen);
    if norm == "auto" {
        st.app.player_langs.set_player_locale(uuid, None);
        let _ = apply_server_links_for_player(st, server, &player).await;
        send_reply(
            sender,
            pfx.legacy(&format!("&a{} Language set to auto.", ExaIcons::CHECK)),
        );
        return Ok(1);
    }

    if !st.app.i18n.has_locale(&norm) {
        return Err(CommandError::CommandFailed(pfx.legacy(&format!(
            "&c{} Unknown locale '&e{chosen}&c'.",
            ExaIcons::CROSS
        ))));
    }

    st.app.player_langs.set_player_locale(uuid, Some(&norm));
    let _ = apply_server_links_for_player(st, server, &player).await;
    send_reply(
        sender,
        pfx.legacy(&format!("&a{} Language set to &e{norm}&a.", ExaIcons::CHECK)),
    );
    Ok(1)
}

async fn handle_shortcut_command(
    st: &Arc<ExaMenusState>,
    sender: &CommandSender,
    server: &Server,
    cmd_key: &str,
    menu_args: Vec<String>,
) -> Result<i32, CommandError> {
    require_perm(sender, st.app.perms, "use").await?;
    let loc = sender_locale(&st.app, sender);
    let pfx = st.app.prefix();
    let players_only = st.app.i18n.tr(&loc, "cmd.players_only", &[]);
    let player = require_player(sender, &players_only, Some(&pfx))?;

    let Some(menu_id) = st.registry.resolve_open_command(cmd_key) else {
        let msg = st
            .app
            .i18n
            .tr(&loc, "cmd.menu_not_found", &[("menu", cmd_key)]);
        send_reply(sender, pfx.legacy(&msg));
        return Ok(0);
    };

    handle_open_for_self(st, server, &player, &menu_id, menu_args).await;
    Ok(1)
}

/// Перехватчик `PlayerCommandPreprocessEvent` как запасной маршрут для `open_command`,
/// если команда ещё не успела попасть в Brigadier.
pub struct OpenCommandPreprocessHandler(pub Arc<ExaMenusState>);

impl EventHandler<PlayerCommandPreprocessEvent> for OpenCommandPreprocessHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerCommandPreprocessEvent>) {
        let Ok(mut ev) = event.get() else {
            return;
        };
        if ev.cancelled {
            return;
        }

        let Some((label, menu_args)) = extract_command_and_args(&ev.command) else {
            return;
        };

        // Команды, зарегистрированные в Brigadier, обрабатываются напрямую Brigadier.
        if self.0.is_brigadier_command(&label) {
            return;
        }

        let Some(menu_id) = self.0.registry.resolve_open_command(&label) else {
            return;
        };

        let base_perm = self.0.app.perms.node("use");
        if !ev.player.has_permission(base_perm).await {
            let loc = self.0.app.player_langs.resolve_for_player(&ev.player);
            let msg = self.0.app.i18n.tr(
                &loc,
                "cmd.no_menu_permission",
                &[("menu", &menu_id)],
            );
            ev.player
                .send_system_message(self.0.app.prefix().legacy(&msg), false);
        } else {
            handle_open_for_self(&self.0, &server, &ev.player, &menu_id, menu_args).await;
        }

        ev.cancelled = true;
        let _ = event.set(ev);
    }
}

async fn handle_open_for_self(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    menu_id: &str,
    args: Vec<String>,
) {
    let opts = OpenMenuOptions::with_args(args);
    match open_menu(state, server, player, menu_id, opts).await {
        OpenMenuStatus::NotFound => {
            let loc = state.app.player_langs.resolve_for_player(player);
            let msg = state
                .app
                .i18n
                .tr(&loc, "cmd.menu_not_found", &[("menu", menu_id)]);
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::NoPermission => {
            let loc = state.app.player_langs.resolve_for_player(player);
            let msg = state
                .app
                .i18n
                .tr(&loc, "cmd.no_menu_permission", &[("menu", menu_id)]);
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::MissingArgs { usage } => {
            let loc = state.app.player_langs.resolve_for_player(player);
            let msg = state.app.i18n.tr(
                &loc,
                "cmd.missing_args",
                &[("menu", menu_id), ("usage", usage.as_str())],
            );
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::Opened | OpenMenuStatus::DeniedByRequirement | OpenMenuStatus::Aborted => {}
    }
}

async fn handle_open_for_other(
    st: &Arc<ExaMenusState>,
    sender: &CommandSender,
    server: &Server,
    menu_id: &str,
    target_name: &str,
    args: Vec<String>,
) -> Result<i32, CommandError> {
    let loc = sender_locale(&st.app, sender);
    let pfx = st.app.prefix();
    let Some(target) = server.get_player_by_name(target_name) else {
        let msg = st
            .app
            .i18n
            .tr(&loc, "cmd.player_not_found", &[("player", target_name)]);
        send_reply(sender, pfx.legacy(&msg));
        return Ok(0);
    };
    let opts = OpenMenuOptions::with_args(args);
    match open_menu(st, server, &target, menu_id, opts).await {
        OpenMenuStatus::NotFound => {
            let msg = st
                .app
                .i18n
                .tr(&loc, "cmd.menu_not_found", &[("menu", menu_id)]);
            send_reply(sender, pfx.legacy(&msg));
            Ok(0)
        }
        OpenMenuStatus::MissingArgs { usage } => {
            let msg = st.app.i18n.tr(
                &loc,
                "cmd.missing_args",
                &[("menu", menu_id), ("usage", usage.as_str())],
            );
            send_reply(sender, pfx.legacy(&msg));
            Ok(0)
        }
        OpenMenuStatus::Opened => {
            let target_display = target.get_name();
            let msg = st.app.i18n.tr(
                &loc,
                "cmd.opened_for_other",
                &[("menu", menu_id), ("player", target_display.as_str())],
            );
            send_reply(sender, pfx.legacy(&msg));
            Ok(1)
        }
        OpenMenuStatus::NoPermission
        | OpenMenuStatus::DeniedByRequirement
        | OpenMenuStatus::Aborted => Ok(0),
    }
}

async fn handle_preview(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    menu_id: &str,
    locale_override: Option<String>,
) {
    let player_loc = state.app.player_langs.resolve_for_player(player);
    let eff_locale = locale_override.clone().unwrap_or_else(|| player_loc.clone());
    let opts = OpenMenuOptions::preview(locale_override, Vec::new());

    match open_menu(state, server, player, menu_id, opts).await {
        OpenMenuStatus::Opened => {
            let msg = state.app.i18n.tr(
                &player_loc,
                "preview.opened",
                &[("menu", menu_id), ("locale", eff_locale.as_str())],
            );
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::NotFound => {
            let msg = state
                .app
                .i18n
                .tr(&player_loc, "cmd.menu_not_found", &[("menu", menu_id)]);
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        _ => {}
    }
}

async fn handle_create_menu(
    state: &Arc<ExaMenusState>,
    sender: &CommandSender,
    server: &Server,
    raw_id: &str,
    size: MenuScreenSize,
) -> Result<i32, CommandError> {
    let loc = sender_locale(&state.app, sender);
    let pfx = state.app.prefix();
    match create_new_menu(state, raw_id, size) {
        Ok(created_id) => {
            sync_dynamic_open_commands(state).await;
            let msg = state.app.i18n.tr(
                &loc,
                "editor.created",
                &[("menu", created_id.as_str()), ("size", size.label())],
            );
            send_reply(sender, pfx.legacy(&msg));
            if let Some(player) = sender.as_player()
                && let Err(err) = open_menu_editor(state, server, &player, &created_id).await
            {
                let emsg = state.app.i18n.tr(&loc, "editor.error", &[("error", &err)]);
                player.send_system_message(pfx.legacy(&emsg), false);
            }
            Ok(1)
        }
        Err(err) => {
            let msg = state.app.i18n.tr(&loc, "editor.error", &[("error", &err)]);
            send_reply(sender, pfx.legacy(&msg));
            Ok(0)
        }
    }
}

async fn handle_clone_menu(
    state: &Arc<ExaMenusState>,
    sender: &CommandSender,
    source_id: &str,
    new_id: &str,
) -> Result<i32, CommandError> {
    let loc = sender_locale(&state.app, sender);
    let pfx = state.app.prefix();
    match clone_menu_file(state, source_id, new_id) {
        Ok(cloned_id) => {
            sync_dynamic_open_commands(state).await;
            let msg = state.app.i18n.tr(
                &loc,
                "cmd.clone_ok",
                &[("source", source_id), ("target", cloned_id.as_str())],
            );
            let comp = pfx.legacy(&msg).add_child(legacy(" ")).add_child(
                clickable_command(
                    &format!("&e[/em edit {cloned_id}]"),
                    &format!("/em edit {cloned_id}"),
                    false,
                    Some(&format!("&7Edit &e{cloned_id}")),
                ),
            );
            send_reply(sender, comp);
            Ok(1)
        }
        Err(err) => {
            let msg = state.app.i18n.tr(&loc, "editor.error", &[("error", &err)]);
            send_reply(sender, pfx.legacy(&msg));
            Ok(0)
        }
    }
}

async fn handle_giveitem(
    state: &Arc<ExaMenusState>,
    sender: &CommandSender,
    server: &Server,
    menu_id: &str,
    target_name: Option<&str>,
) -> Result<i32, CommandError> {
    let loc = sender_locale(&state.app, sender);
    let pfx = state.app.prefix();

    let Some(menu) = state.registry.get_menu(menu_id) else {
        let msg = state
            .app
            .i18n
            .tr(&loc, "cmd.menu_not_found", &[("menu", menu_id)]);
        send_reply(sender, pfx.legacy(&msg));
        return Ok(0);
    };

    let target = if let Some(name) = target_name {
        let Some(p) = server.get_player_by_name(name) else {
            let msg = state
                .app
                .i18n
                .tr(&loc, "cmd.player_not_found", &[("player", name)]);
            send_reply(sender, pfx.legacy(&msg));
            return Ok(0);
        };
        p
    } else {
        let players_only = state.app.i18n.tr(&loc, "cmd.players_only", &[]);
        require_player(sender, &players_only, Some(&pfx))?
    };

    let target_loc = state.app.player_langs.resolve_for_player(&target);
    let def_loc = state.app.i18n.default_locale();
    let engine = state.placeholder_engine();
    let locals = std::collections::HashMap::new();
    let pctx = PlaceholderContext::for_player(&target, server, &locals);
    let snap = engine.resolve_keys(&pctx, &menu.referenced_placeholders).await;

    let spec = if let Some(ref open_btn) = menu.open_item {
        build_button_item_spec(open_btn, &snap, &target_loc, &def_loc, Some(1))
    } else {
        let title = snap.apply(menu.title.resolve(&target_loc, &def_loc));
        GuiItemSpec::new("minecraft:compass", 1)
            .name(title)
            .glint(true)
            .lore(vec![format!("&7Right-Click to open &e{}", menu.id)])
    };

    let stack = spec.build_stack().await;
    ExaPdc::new("ExaMenus")
        .set_string(&stack, PDC_OPEN_MENU_KEY, &menu.id)
        .await;
    let _ = target.get_inventory().give_item(stack, true).await;

    if target_name.is_some() {
        let display_name = target.get_name();
        let msg = state.app.i18n.tr(
            &loc,
            "cmd.giveitem_other",
            &[("menu", menu.id.as_str()), ("player", display_name.as_str())],
        );
        send_reply(sender, pfx.legacy(&msg));
    } else {
        let msg = state
            .app
            .i18n
            .tr(&loc, "cmd.giveitem_ok", &[("menu", menu.id.as_str())]);
        send_reply(sender, pfx.legacy(&msg));
    }

    Ok(1)
}

fn send_validation_report(
    app: &ExaApp<ExaMenusConfig>,
    sender: &CommandSender,
    locale: &str,
    report: &ValidationReport,
) {
    let pfx = app.prefix();
    let header = app.i18n.tr(
        locale,
        "cmd.validate_header",
        &[
            ("menus", &report.menus_loaded.to_string()),
            ("templates", &report.templates_loaded.to_string()),
        ],
    );
    send_reply(sender, pfx.legacy(&header));

    if report.is_clean() {
        let ok = app.i18n.tr(locale, "cmd.validate_ok", &[]);
        send_reply(sender, legacy(&ok));
        return;
    }

    for issue in report.issues.iter().take(MAX_CHAT_DIAGNOSTICS) {
        let key = match issue.severity {
            IssueSeverity::Error => "cmd.validate_error_line",
            IssueSeverity::Warning => "cmd.validate_warn_line",
        };
        let line = app.i18n.tr(
            locale,
            key,
            &[("source", &issue.source), ("message", &issue.message)],
        );
        send_reply(sender, legacy(&line));
    }

    if report.issues.len() > MAX_CHAT_DIAGNOSTICS {
        let more = (report.issues.len() - MAX_CHAT_DIAGNOSTICS).to_string();
        let line = app
            .i18n
            .tr(locale, "cmd.validate_truncated", &[("more", &more)]);
        send_reply(sender, legacy(&line));
    }

    let summary = app.i18n.tr(
        locale,
        "cmd.validate_summary",
        &[
            ("errors", &report.error_count().to_string()),
            ("warnings", &report.warning_count().to_string()),
        ],
    );
    send_reply(sender, legacy(&summary));
}

pub fn log_validation_report(report: &ValidationReport) {
    for issue in &report.issues {
        match issue.severity {
            IssueSeverity::Error => {
                tracing::error!(source = %issue.source, "{}", issue.message);
            }
            IssueSeverity::Warning => {
                tracing::warn!(source = %issue.source, "{}", issue.message);
            }
        }
    }
    tracing::info!(
        menus = report.menus_loaded,
        templates = report.templates_loaded,
        errors = report.error_count(),
        warnings = report.warning_count(),
        "ExaMenus catalog loaded"
    );
}

fn extract_command_and_args(raw_command: &str) -> Option<(String, Vec<String>)> {
    let trimmed = raw_command.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = split_cli_args(trimmed);
    if parts.is_empty() {
        return None;
    }
    let label = parts.remove(0).to_ascii_lowercase();
    if label.is_empty() {
        return None;
    }
    Some((label, parts))
}

/// Разбивает строку аргументов по пробелам с поддержкой кавычек (`"..."` и `'...'`).
fn split_cli_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_command_and_args_cleanly() {
        assert_eq!(
            extract_command_and_args("/Hub arg1 \"hello world\""),
            Some((
                "hub".to_owned(),
                vec!["arg1".to_owned(), "hello world".to_owned()]
            ))
        );
        assert_eq!(
            extract_command_and_args("quickshop"),
            Some(("quickshop".to_owned(), Vec::new()))
        );
        assert_eq!(extract_command_and_args("   /   "), None);
    }
}
