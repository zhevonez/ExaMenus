use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use exa_core::app::ExaApp;
use exa_core::cooldown::CooldownMap;
use exa_core::forms::FormManager;
use exa_core::gui::{
    ClickOutcome, ClickPolicy, ConfirmScreen, GuiClickContext, GuiCloseContext, GuiCloseReason,
    GuiContext, GuiItemSpec, GuiScreen, GuiSlot,
};
use exa_core::item_snapshot::normalize_item_key;
use exa_core::placeholders::{PlaceholderContext, PlaceholderEngine, PlaceholderSnapshot};
use exa_core::prompts::{PromptCancelReason, PromptRequest};
use exa_core::text::{clickable_command, legacy};
use exa_core::time_fmt::format_duration_compact;
use exa_core::uuid::ExaUuid;
use pumpkin_plugin_api::common::ClickType;
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{Context, LocalBoxFuture, Screen, Server, TextComponent, scheduler};

use crate::actions::{
    ActionExecContext, ActionOutcome, ParsedAction, PromptType, execute_actions, parse_action,
    validate_prompt_input,
};
use crate::bedrock_forms::{
    open_bedrock_confirm_form, open_bedrock_form_menu, open_bedrock_prompt_form,
};
use crate::conditions::{ConditionEvalContext, FrameBalanceCache, evaluate_block};
use crate::config::ExaMenusConfig;
use crate::cooldown_store::ButtonCooldownStore;
use crate::java_dialogs::{DialogManager, open_java_confirm_dialog, open_java_dialog_menu};
use crate::registry::{
    CompiledButton, CompiledButtonFrame, CompiledMenu, CompiledPagination, MenuRegistry,
};
use crate::schema::{MenuRenderMode, PaginationSource, RequirementBlock};

const MAX_OPEN_REDIRECTS: usize = 4;
const MAX_NAV_HISTORY: usize = 8;

/// Запись стека навигации для действия `[back]`.
#[derive(Debug, Clone)]
pub struct NavEntry {
    pub menu_id: String,
    pub args: Vec<String>,
    pub locals: HashMap<String, String>,
    pub page: usize,
    pub preview_mode: bool,
    pub locale_override: Option<String>,
    pub render_override: Option<MenuRenderMode>,
}

/// Описание открытого Chest GUI игрока для безопасного переоткрытия/закрытия при `/em reload`.
#[derive(Debug, Clone)]
pub struct ActiveGuiSession {
    pub menu_id: String,
    pub args: Vec<String>,
    pub locals: HashMap<String, String>,
    pub page: usize,
    pub preview_mode: bool,
    pub locale_override: Option<String>,
    pub render_override: Option<MenuRenderMode>,
}

/// Центральное разделяемое состояние плагина `ExaMenus`.
pub struct ExaMenusState {
    /// Контекст плагина для динамической регистрации `open_command` в Brigadier без рестарта.
    pub context: Arc<Context>,
    pub app: Arc<ExaApp<ExaMenusConfig>>,
    /// Кэшированный снимок конфига (`Arc` без клонирования на каждый тик/клик).
    pub cached_config: RwLock<Arc<ExaMenusConfig>>,
    pub registry: Arc<MenuRegistry>,
    pub placeholders: RwLock<Arc<PlaceholderEngine>>,
    /// Персональные кулдауны кнопок и групп с персистом длинных кулдаунов в `cooldowns.json`.
    pub button_cooldowns: Arc<ButtonCooldownStore>,
    /// Дебаунс кликов для Bedrock Forms и Java Dialogs.
    pub non_gui_click_cooldowns: CooldownMap<ExaUuid>,
    /// Дебаунс ПКМ-открытия меню через PDC-предметы (`open_item`).
    pub item_open_cooldowns: CooldownMap<ExaUuid>,
    /// Менеджер нативных Bedrock Edition Forms.
    pub forms: Arc<FormManager>,
    /// Маршрутизатор кликов по Java 1.21.6+ Dialogs.
    pub dialogs: Arc<DialogManager>,
    /// Имена `open_command`, зарегистрированные в Brigadier.
    pub brigadier_commands: RwLock<HashSet<String>>,
    /// Стек истории меню на игрока для действия `[back]`.
    pub nav_history: RwLock<HashMap<ExaUuid, Vec<NavEntry>>>,
    /// Активные открытые Chest GUI для автообновления/закрытия при `/em reload`.
    pub active_gui_sessions: RwLock<HashMap<ExaUuid, ActiveGuiSession>>,
    /// Монотонный счётчик кликов для идемпотентных ключей `ExaEconomy`.
    pub click_seq: AtomicU64,
}

impl ExaMenusState {
    #[must_use]
    pub fn config(&self) -> Arc<ExaMenusConfig> {
        let guard = self
            .cached_config
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&guard)
    }

    pub fn refresh_cached_config(&self) {
        let fresh = Arc::new(self.app.config.read(Clone::clone));
        let mut guard = self
            .cached_config
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = fresh;
    }

    #[must_use]
    pub fn placeholder_engine(&self) -> Arc<PlaceholderEngine> {
        let guard = self
            .placeholders
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&guard)
    }

    pub fn rebuild_placeholders(&self) {
        let cfg = self.config();
        let engine = build_placeholder_engine(&cfg);
        let mut guard = self
            .placeholders
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Arc::new(engine);
    }

    #[must_use]
    pub fn is_brigadier_command(&self, cmd_lower: &str) -> bool {
        let guard = self
            .brigadier_commands
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        guard.contains(cmd_lower)
    }

    pub fn mark_brigadier_command(&self, cmd_lower: String) {
        let mut guard = self
            .brigadier_commands
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        guard.insert(cmd_lower);
    }

    #[must_use]
    pub fn next_click_seq(&self) -> u64 {
        self.click_seq.fetch_add(1, Ordering::Relaxed)
    }

    #[must_use]
    pub fn check_non_gui_click_cooldown(
        &self,
        player_uuid: ExaUuid,
        menu_cooldown_ms: Option<u64>,
    ) -> bool {
        let ms = menu_cooldown_ms.unwrap_or_else(|| self.config().general.default_click_cooldown_ms);
        if ms == 0 {
            return true;
        }
        self.non_gui_click_cooldowns
            .check_and_set(player_uuid, Duration::from_millis(ms))
            .is_ok()
    }

    pub fn push_nav_history(&self, player_uuid: ExaUuid, entry: NavEntry) {
        let mut map = self
            .nav_history
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let stack = map.entry(player_uuid).or_default();
        if stack.len() >= MAX_NAV_HISTORY {
            stack.remove(0);
        }
        stack.push(entry);
    }

    #[must_use]
    pub fn pop_nav_history(&self, player_uuid: ExaUuid) -> Option<NavEntry> {
        let mut map = self
            .nav_history
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = map.get_mut(&player_uuid).and_then(Vec::pop);
        if map.get(&player_uuid).is_some_and(Vec::is_empty) {
            map.remove(&player_uuid);
        }
        entry
    }

    pub fn clear_player_transient_state(&self, player_uuid: ExaUuid) {
        {
            let mut nav = self
                .nav_history
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            nav.remove(&player_uuid);
        }
        {
            let mut active = self
                .active_gui_sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            active.remove(&player_uuid);
        }
        let _ = self.non_gui_click_cooldowns.clear(&player_uuid);
        let _ = self.item_open_cooldowns.clear(&player_uuid);
    }

    pub fn track_active_gui(&self, player_uuid: ExaUuid, info: ActiveGuiSession) {
        let mut map = self
            .active_gui_sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.insert(player_uuid, info);
    }

    pub fn untrack_active_gui(&self, player_uuid: ExaUuid) {
        let mut map = self
            .active_gui_sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.remove(&player_uuid);
    }
}

/// Собирает `PlaceholderEngine` с дефолтными `Exa*` IPC-провайдерами и конфигом плагина.
#[must_use]
pub fn build_placeholder_engine(cfg: &ExaMenusConfig) -> PlaceholderEngine {
    let engine = PlaceholderEngine::new();
    let eco_plugin = cfg.economy.plugin_name.trim();
    if !eco_plugin.is_empty() {
        engine.register_exa_ipc(eco_plugin.to_owned(), vec!["eco_".to_owned()]);
    }
    for extra in &cfg.placeholders.extra_ipc_plugins {
        let plugin = extra.plugin.trim();
        if !plugin.is_empty() {
            engine.register_exa_ipc(plugin.to_owned(), extra.prefixes.clone());
        }
    }
    engine
}

/// Опции открытия меню (аргументы `/menu <id> [args...]`, локаль, страница, режим рендера и `/em preview`).
#[derive(Debug, Clone)]
pub struct OpenMenuOptions {
    pub args: Vec<String>,
    pub locals: HashMap<String, String>,
    pub preview_mode: bool,
    pub locale_override: Option<String>,
    pub render_override: Option<MenuRenderMode>,
    pub page: usize,
    pub run_open_hooks: bool,
}

impl Default for OpenMenuOptions {
    fn default() -> Self {
        Self {
            args: Vec::new(),
            locals: HashMap::new(),
            preview_mode: false,
            locale_override: None,
            render_override: None,
            page: 0,
            run_open_hooks: true,
        }
    }
}

impl OpenMenuOptions {
    #[must_use]
    pub fn with_args(args: Vec<String>) -> Self {
        Self {
            args,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn preview(locale_override: Option<String>, args: Vec<String>) -> Self {
        Self {
            args,
            preview_mode: true,
            locale_override,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_render(mut self, mode: MenuRenderMode) -> Self {
        self.render_override = Some(mode);
        self
    }
}

/// Результат попытки открыть меню для игрока.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenMenuStatus {
    Opened,
    NotFound,
    NoPermission,
    MissingArgs { usage: String },
    DeniedByRequirement,
    Aborted,
}

/// Подготовленные данные меню после проверки прав, аргументов, `open_requirement` и `open_actions`.
pub(crate) struct PreparedMenuData {
    pub menu: Arc<CompiledMenu>,
    pub snapshot: PlaceholderSnapshot,
    pub locals: HashMap<String, String>,
    pub locale: String,
    pub default_locale: String,
    pub preview_mode: bool,
    pub args: Vec<String>,
    pub render_override: Option<MenuRenderMode>,
    pub page: usize,
}

enum PrepareResult {
    Ready(Box<PreparedMenuData>),
    NotFound,
    NoPermission,
    MissingArgs(String),
    Denied,
    Aborted,
}

/// Видимая кнопка для Bedrock Forms и Java Dialogs (включая элементы пагинации).
#[derive(Clone)]
pub(crate) struct VisibleButtonEntry {
    pub slot: u32,
    pub button: Arc<CompiledButton>,
    pub item_snapshot: Option<PlaceholderSnapshot>,
    pub item_locals: Option<HashMap<String, String>>,
}

/// Аргументы для обработки клика из Bedrock Form / Java Dialog.
pub(crate) struct DetachedClickArgs<'a> {
    pub state: &'a Arc<ExaMenusState>,
    pub server: &'a Server,
    pub player: &'a Player,
    pub player_uuid: ExaUuid,
    pub menu: &'a Arc<CompiledMenu>,
    pub button: &'a Arc<CompiledButton>,
    pub snapshot: &'a PlaceholderSnapshot,
    pub locals: &'a HashMap<String, String>,
    pub locale: &'a str,
    pub default_locale: &'a str,
    pub is_preview: bool,
    pub raw_args: &'a [String],
    pub page: usize,
    pub origin_mode: MenuRenderMode,
}

/// Контекст отложенного / продолженного выполнения действий (`[delay]`, `[prompt]`, `[confirm]`).
#[derive(Clone)]
struct DetachedFlowContext {
    menu_id: String,
    button_id: Option<String>,
    locals: HashMap<String, String>,
    preview_mode: bool,
    locale_override: Option<String>,
    origin_mode: MenuRenderMode,
    page: usize,
    raw_args: Vec<String>,
}

/// Переоткрывает (или закрывает, если удалено) все открытые Chest GUI после `/em reload`.
pub async fn reopen_active_menus_after_reload(state: &Arc<ExaMenusState>, server: &Server) {
    let entries: Vec<(ExaUuid, ActiveGuiSession)> = {
        let map = state
            .active_gui_sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        map.iter().map(|(k, v)| (*k, v.clone())).collect()
    };

    for (uuid, info) in entries {
        let Some(player) = server.get_player_by_uuid(uuid.to_wit()) else {
            state.untrack_active_gui(uuid);
            continue;
        };

        if state.registry.get_menu(&info.menu_id).is_some() {
            let opts = OpenMenuOptions {
                args: info.args,
                locals: info.locals,
                preview_mode: info.preview_mode,
                locale_override: info.locale_override,
                render_override: info.render_override,
                page: info.page,
                run_open_hooks: false,
            };
            let _ = open_menu(state, server, &player, &info.menu_id, opts).await;
        } else if let Some(gui) = state.app.gui() {
            let _ = gui.close_player(server, uuid).await;
            state.untrack_active_gui(uuid);
        }
    }
}

/// Открывает меню `menu_id` для игрока `player` с автовыбором рендера
/// (Java Chest GUI / Java 1.21.6+ Dialog / Bedrock SimpleForm).
pub async fn open_menu(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    menu_id: &str,
    options: OpenMenuOptions,
) -> OpenMenuStatus {
    match prepare_menu_data(state, server, player, menu_id, options).await {
        PrepareResult::Ready(prepared) => {
            dispatch_prepared_menu(state, server, player, *prepared).await;
            OpenMenuStatus::Opened
        }
        PrepareResult::NotFound => OpenMenuStatus::NotFound,
        PrepareResult::NoPermission => OpenMenuStatus::NoPermission,
        PrepareResult::MissingArgs(usage) => OpenMenuStatus::MissingArgs { usage },
        PrepareResult::Denied => OpenMenuStatus::DeniedByRequirement,
        PrepareResult::Aborted => OpenMenuStatus::Aborted,
    }
}

/// Боксованный вариант `open_menu` для безопасной рекурсии из обработчиков форм/диалогов/промптов.
pub(crate) fn open_menu_boxed<'a>(
    state: &'a Arc<ExaMenusState>,
    server: &'a Server,
    player: &'a Player,
    menu_id: &'a str,
    options: OpenMenuOptions,
) -> LocalBoxFuture<'a, OpenMenuStatus> {
    Box::pin(open_menu(state, server, player, menu_id, options))
}

async fn dispatch_prepared_menu(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    prepared: PreparedMenuData,
) {
    let effective_mode = prepared.render_override.unwrap_or(prepared.menu.render_mode);
    let is_bedrock = player.as_bedrock().is_some();
    let is_java = player.as_java().is_some();
    let auto_bedrock = state.config().bedrock.auto_render_forms;
    let menu_bedrock_enabled = prepared.menu.bedrock.enabled.unwrap_or(auto_bedrock);

    // 1. Java 1.21.6+ Dialog
    if is_java && effective_mode == MenuRenderMode::JavaDialog {
        let _ = open_java_dialog_menu(state, server, player, prepared).await;
        return;
    }

    // 2. Bedrock SimpleForm (явный режим, авто-режим или fallback с JavaDialog на Bedrock)
    let use_bedrock_form = is_bedrock
        && matches!(
            effective_mode,
            MenuRenderMode::BedrockForm | MenuRenderMode::JavaDialog
        )
        || (is_bedrock && effective_mode == MenuRenderMode::Auto && menu_bedrock_enabled);

    if use_bedrock_form {
        let _ = open_bedrock_form_menu(state, server, player, prepared).await;
        return;
    }

    // 3. Классический контейнер-инвентарь (Chest GUI)
    if let Some(gui) = state.app.gui() {
        let uuid = ExaUuid::from_wit(player.get_id());
        state.track_active_gui(
            uuid,
            ActiveGuiSession {
                menu_id: prepared.menu.id.clone(),
                args: prepared.args.clone(),
                locals: prepared.locals.clone(),
                page: prepared.page,
                preview_mode: prepared.preview_mode,
                locale_override: if prepared.preview_mode {
                    Some(prepared.locale.clone())
                } else {
                    None
                },
                render_override: prepared.render_override,
            },
        );
        let screen = build_compiled_screen(state, prepared);
        gui.open(server, player, screen).await;
    }
}

fn build_compiled_screen(
    state: &Arc<ExaMenusState>,
    prepared: PreparedMenuData,
) -> CompiledMenuScreen {
    let cooldown_ms = prepared
        .menu
        .click_cooldown_ms
        .unwrap_or_else(|| state.config().general.default_click_cooldown_ms);

    CompiledMenuScreen {
        state: Arc::clone(state),
        menu: prepared.menu,
        snapshot: RwLock::new(prepared.snapshot),
        initial_render_done: AtomicBool::new(false),
        explicit_close_action: AtomicBool::new(false),
        displayed_slots: RwLock::new(HashMap::new()),
        locals: RwLock::new(prepared.locals),
        raw_args: prepared.args,
        locale: prepared.locale,
        default_locale: prepared.default_locale,
        preview_mode: prepared.preview_mode,
        render_override: prepared.render_override,
        page: AtomicUsize::new(prepared.page),
        elapsed_ticks: AtomicU64::new(0),
        click_cooldown: if cooldown_ms > 0 {
            Some(Duration::from_millis(cooldown_ms))
        } else {
            None
        },
    }
}

async fn prepare_menu_data(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    initial_menu_id: &str,
    mut options: OpenMenuOptions,
) -> PrepareResult {
    let mut current_id = initial_menu_id.trim().to_owned();
    let player_uuid = ExaUuid::from_wit(player.get_id());
    let default_locale = state.app.i18n.default_locale();
    let effective_locale = options
        .locale_override
        .clone()
        .unwrap_or_else(|| state.app.player_langs.resolve_for_player(player));

    for _ in 0..=MAX_OPEN_REDIRECTS {
        let Some(menu) = state.registry.get_menu(&current_id) else {
            return PrepareResult::NotFound;
        };

        if !options.preview_mode
            && let Some(ref perm) = menu.open_permission
            && !player.has_permission(perm.clone()).await
        {
            return PrepareResult::NoPermission;
        }

        let mut locals = options.locals.clone();
        if !bind_menu_args(&menu, &options.args, &mut locals) && !options.preview_mode {
            let usage = menu
                .args_usage
                .as_ref()
                .map(|u| u.resolve(&effective_locale, &default_locale).to_owned())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| menu.default_usage_hint());
            return PrepareResult::MissingArgs(usage);
        }

        // Инжектим мета-переменные пагинации (page, max_page, total_items, has_next_page, has_prev_page)
        let clamped_page = inject_pagination_locals(&menu, server, options.page, &mut locals);

        let snapshot = resolve_menu_snapshot(state, server, player, &menu, &locals).await;
        let cfg = state.config();

        if !options.preview_mode && options.run_open_hooks {
            if let Some(ref open_req) = menu.open_requirement {
                let balance_cache = FrameBalanceCache::new();
                let cond_ctx = ConditionEvalContext {
                    player,
                    player_uuid,
                    snapshot: &snapshot,
                    eco_cfg: &cfg.economy,
                    button_cooldowns: &state.button_cooldowns,
                    balance_cache: Some(&balance_cache),
                };
                if !evaluate_block(open_req, &cond_ctx).await {
                    if !open_req.deny_actions.is_empty() {
                        let act_ctx = ActionExecContext {
                            app: &state.app,
                            cfg: &cfg,
                            registry: &state.registry,
                            server,
                            player,
                            player_uuid,
                            snapshot: &snapshot,
                            locals: None,
                            menu_id: &menu.id,
                            button_id: None,
                            click_seq: state.next_click_seq(),
                        };
                        let outcome = execute_actions(&open_req.deny_actions, &act_ctx).await;
                        handle_background_outcome(
                            state,
                            server,
                            player,
                            player_uuid,
                            DetachedFlowContext {
                                menu_id: menu.id.clone(),
                                button_id: None,
                                locals: locals.clone(),
                                preview_mode: false,
                                locale_override: options.locale_override.clone(),
                                origin_mode: menu.render_mode,
                                page: clamped_page,
                                raw_args: options.args.clone(),
                            },
                            outcome,
                        )
                        .await;
                    }
                    return PrepareResult::Denied;
                }
            }

            if !menu.open_actions.is_empty() {
                let locals_lock = RwLock::new(locals.clone());
                let act_ctx = ActionExecContext {
                    app: &state.app,
                    cfg: &cfg,
                    registry: &state.registry,
                    server,
                    player,
                    player_uuid,
                    snapshot: &snapshot,
                    locals: Some(&locals_lock),
                    menu_id: &menu.id,
                    button_id: None,
                    click_seq: state.next_click_seq(),
                };
                let outcome = execute_actions(&menu.open_actions, &act_ctx).await;
                locals = locals_lock
                    .into_inner()
                    .unwrap_or_else(PoisonError::into_inner);
                match outcome {
                    ActionOutcome::Close | ActionOutcome::Aborted | ActionOutcome::Back => {
                        return PrepareResult::Aborted;
                    }
                    ActionOutcome::OpenMenu {
                        menu_id: redirect_id,
                        args: redirect_args,
                    } => {
                        current_id = redirect_id;
                        options.args = redirect_args;
                        options.locals = locals;
                        options.page = 0;
                        continue;
                    }
                    ActionOutcome::OpenEnderChest => {
                        player.open_ender_chest().await;
                        return PrepareResult::Aborted;
                    }
                    other => {
                        handle_background_outcome(
                            state,
                            server,
                            player,
                            player_uuid,
                            DetachedFlowContext {
                                menu_id: menu.id.clone(),
                                button_id: None,
                                locals: locals.clone(),
                                preview_mode: false,
                                locale_override: options.locale_override.clone(),
                                origin_mode: menu.render_mode,
                                page: clamped_page,
                                raw_args: options.args.clone(),
                            },
                            other,
                        )
                        .await;
                    }
                }
            }
        }

        // Если open_actions изменили locals через [set_var]/[math_var], пересобираем snapshot
        let final_snapshot = if !options.preview_mode && options.run_open_hooks && !menu.open_actions.is_empty() {
            resolve_menu_snapshot(state, server, player, &menu, &locals).await
        } else {
            snapshot
        };

        return PrepareResult::Ready(Box::new(PreparedMenuData {
            menu,
            snapshot: final_snapshot,
            locals,
            locale: effective_locale,
            default_locale,
            preview_mode: options.preview_mode,
            args: options.args,
            render_override: options.render_override,
            page: clamped_page,
        }));
    }

    PrepareResult::Aborted
}

/// Вычисляет и подставляет `%page%`, `%max_page%`, `%total_items%`, `%has_next_page%`, `%has_prev_page%`.
/// Возвращает корректный 0-based индекс страницы.
fn inject_pagination_locals(
    menu: &CompiledMenu,
    server: &Server,
    requested_page: usize,
    locals: &mut HashMap<String, String>,
) -> usize {
    let Some(ref pag) = menu.pagination else {
        return 0;
    };
    let total = match pag.source {
        PaginationSource::List => pag.items.len(),
        PaginationSource::OnlinePlayers => server.get_all_players().len(),
    };
    let per_page = pag.content_slots.len().max(1);
    let max_pages = total.div_ceil(per_page).max(1);
    let page = requested_page.min(max_pages - 1);

    locals.insert("page".to_owned(), (page + 1).to_string());
    locals.insert("max_page".to_owned(), max_pages.to_string());
    locals.insert("total_items".to_owned(), total.to_string());
    locals.insert(
        "has_next_page".to_owned(),
        if page + 1 < max_pages { "true" } else { "false" }.to_owned(),
    );
    locals.insert(
        "has_prev_page".to_owned(),
        if page > 0 { "true" } else { "false" }.to_owned(),
    );
    page
}

/// Строит элементы текущей страницы пагинации `(slot, item_locals_map)`.
fn collect_page_items(
    pag: &CompiledPagination,
    server: &Server,
    page: usize,
) -> Vec<(u32, Option<HashMap<String, String>>)> {
    let per_page = pag.content_slots.len();
    if per_page == 0 {
        return Vec::new();
    }
    let start = page.saturating_mul(per_page);

    let all_rows: Vec<BTreeMap<String, String>> = match pag.source {
        PaginationSource::List => pag.items.clone(),
        PaginationSource::OnlinePlayers => {
            let mut players = server.get_all_players();
            players.sort_by_key(Player::get_name);
            players
                .into_iter()
                .map(|p| {
                    let mut row = BTreeMap::new();
                    row.insert("player_name".to_owned(), p.get_name());
                    row.insert(
                        "player_uuid".to_owned(),
                        ExaUuid::from_wit(p.get_id()).to_string(),
                    );
                    row.insert("player_world".to_owned(), p.get_world().get_name());
                    row.insert("player_ping".to_owned(), p.get_ping().to_string());
                    row
                })
                .collect()
        }
    };

    let mut out = Vec::with_capacity(per_page);
    for (offset, &slot) in pag.content_slots.iter().enumerate() {
        let global_idx = start + offset;
        if let Some(row) = all_rows.get(global_idx) {
            let mut vars = HashMap::with_capacity(row.len() + 1);
            vars.insert("item_index".to_owned(), (global_idx + 1).to_string());
            for (k, v) in row {
                vars.insert(format!("item_{k}"), v.clone());
            }
            out.push((slot, Some(vars)));
        } else {
            out.push((slot, None));
        }
    }
    out
}

fn extend_snapshot_with_vars(
    base: &PlaceholderSnapshot,
    extra: &HashMap<String, String>,
) -> PlaceholderSnapshot {
    let mut copy = base.clone();
    for (k, v) in extra {
        copy.insert(k.clone(), v.clone());
    }
    copy
}

/// Собирает видимые кнопки меню (включая элементы пагинации) для Bedrock Forms и Java Dialogs.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn collect_visible_buttons(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    player_uuid: ExaUuid,
    menu: &CompiledMenu,
    snapshot: &PlaceholderSnapshot,
    _locals: &HashMap<String, String>,
    page: usize,
    hide_decorative: bool,
    for_bedrock: bool,
) -> Vec<VisibleButtonEntry> {
    let cfg = state.config();
    let balance_cache = FrameBalanceCache::new();
    let cond_ctx = ConditionEvalContext {
        player,
        player_uuid,
        snapshot,
        eco_cfg: &cfg.economy,
        button_cooldowns: &state.button_cooldowns,
        balance_cache: Some(&balance_cache),
    };

    let mut by_slot: BTreeMap<u32, VisibleButtonEntry> = BTreeMap::new();

    for (&slot, layers) in &menu.slot_layers {
        let mut chosen: Option<&Arc<CompiledButton>> = None;
        for btn in layers {
            if let Some(ref view_req) = btn.view_requirement
                && !evaluate_block(view_req, &cond_ctx).await
            {
                continue;
            }
            chosen = Some(btn);
            break;
        }
        let Some(btn) = chosen else {
            continue;
        };
        if for_bedrock && btn.bedrock_hidden {
            continue;
        }
        if !for_bedrock && btn.dialog_hidden {
            continue;
        }
        if hide_decorative && btn.is_decorative() {
            continue;
        }
        by_slot.insert(
            slot,
            VisibleButtonEntry {
                slot,
                button: Arc::clone(btn),
                item_snapshot: None,
                item_locals: None,
            },
        );
    }

    // Добавляем элементы текущей страницы пагинации
    if let Some(ref pag) = menu.pagination {
        for (slot, maybe_vars) in collect_page_items(pag, server, page) {
            let Some(vars) = maybe_vars else {
                continue;
            };
            let item_snap = extend_snapshot_with_vars(snapshot, &vars);
            if let Some(ref view_req) = pag.item_template.view_requirement {
                let item_cond_ctx = ConditionEvalContext {
                    player,
                    player_uuid,
                    snapshot: &item_snap,
                    eco_cfg: &cfg.economy,
                    button_cooldowns: &state.button_cooldowns,
                    balance_cache: Some(&balance_cache),
                };
                if !evaluate_block(view_req, &item_cond_ctx).await {
                    continue;
                }
            }
            if for_bedrock && pag.item_template.bedrock_hidden {
                continue;
            }
            if !for_bedrock && pag.item_template.dialog_hidden {
                continue;
            }
            by_slot.insert(
                slot,
                VisibleButtonEntry {
                    slot,
                    button: Arc::clone(&pag.item_template),
                    item_snapshot: Some(item_snap),
                    item_locals: Some(vars),
                },
            );
        }
    }

    by_slot.into_values().collect()
}

/// Выполняет `close_actions` меню при закрытии Bedrock Form.
pub(crate) async fn run_close_actions_for_player(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    player_uuid: ExaUuid,
    menu: &CompiledMenu,
    snapshot: &PlaceholderSnapshot,
    locals: &HashMap<String, String>,
) {
    if menu.close_actions.is_empty() {
        return;
    }
    let cfg = state.config();
    let act_ctx = ActionExecContext {
        app: &state.app,
        cfg: &cfg,
        registry: &state.registry,
        server,
        player,
        player_uuid,
        snapshot,
        locals: None,
        menu_id: &menu.id,
        button_id: None,
        click_seq: state.next_click_seq(),
    };
    let outcome = execute_actions(&menu.close_actions, &act_ctx).await;
    handle_background_outcome(
        state,
        server,
        player,
        player_uuid,
        DetachedFlowContext {
            menu_id: menu.id.clone(),
            button_id: None,
            locals: locals.clone(),
            preview_mode: false,
            locale_override: None,
            origin_mode: menu.render_mode,
            page: 0,
            raw_args: Vec::new(),
        },
        outcome,
    )
    .await;
}

/// Выполняет клик по кнопке из Bedrock Form или Java Dialog (вне `GuiScreen`).
pub(crate) async fn execute_button_click_detached(args: DetachedClickArgs<'_>) {
    let DetachedClickArgs {
        state,
        server,
        player,
        player_uuid,
        menu,
        button,
        snapshot,
        locals,
        locale,
        default_locale,
        is_preview,
        raw_args,
        page,
        origin_mode,
    } = args;

    if is_preview {
        return;
    }

    let cfg = state.config();

    // 1. Кулдаун кнопки
    if let Some(cd_dur) = button.cooldown {
        let bypassed = match button.cooldown_bypass_permission {
            Some(ref perm) => player.has_permission(perm.clone()).await,
            None => false,
        };
        if !bypassed {
            let cd_key = button.cooldown_key(&menu.id);
            if let Some(remaining) = state.button_cooldowns.remaining(player_uuid, &cd_key) {
                let cd_snap = extend_snapshot_with_cooldown(snapshot, Some(remaining));
                if !button.cooldown_actions.is_empty() {
                    let act_ctx = ActionExecContext {
                        app: &state.app,
                        cfg: &cfg,
                        registry: &state.registry,
                        server,
                        player,
                        player_uuid,
                        snapshot: &cd_snap,
                        locals: None,
                        menu_id: &menu.id,
                        button_id: Some(&button.id),
                        click_seq: state.next_click_seq(),
                    };
                    let outcome = execute_actions(&button.cooldown_actions, &act_ctx).await;
                    handle_background_outcome(
                        state,
                        server,
                        player,
                        player_uuid,
                        DetachedFlowContext {
                            menu_id: menu.id.clone(),
                            button_id: Some(button.id.clone()),
                            locals: locals.clone(),
                            preview_mode: false,
                            locale_override: None,
                            origin_mode,
                            page,
                            raw_args: raw_args.to_vec(),
                        },
                        outcome,
                    )
                    .await;
                } else {
                    send_cooldown_notice(state, player, locale, default_locale, button, remaining, &cd_snap);
                }
                return;
            }
            state.button_cooldowns.set(player_uuid, cd_key, cd_dur);
        }
    }

    // 2. Условия клика
    let click_req = button
        .left_click_requirement
        .as_ref()
        .or(button.click_requirement.as_ref());
    if let Some(req) = click_req {
        let balance_cache = FrameBalanceCache::new();
        let cond_ctx = ConditionEvalContext {
            player,
            player_uuid,
            snapshot,
            eco_cfg: &cfg.economy,
            button_cooldowns: &state.button_cooldowns,
            balance_cache: Some(&balance_cache),
        };
        if !evaluate_block(req, &cond_ctx).await {
            if !req.deny_actions.is_empty() {
                let act_ctx = ActionExecContext {
                    app: &state.app,
                    cfg: &cfg,
                    registry: &state.registry,
                    server,
                    player,
                    player_uuid,
                    snapshot,
                    locals: None,
                    menu_id: &menu.id,
                    button_id: Some(&button.id),
                    click_seq: state.next_click_seq(),
                };
                let outcome = execute_actions(&req.deny_actions, &act_ctx).await;
                apply_detached_action_outcome(
                    state,
                    server,
                    player,
                    player_uuid,
                    menu,
                    Some(&button.id),
                    locals,
                    raw_args,
                    page,
                    origin_mode,
                    outcome,
                )
                .await;
            }
            return;
        }
    }

    // 3. Действия клика
    let actions: &[String] = button
        .left_click_actions
        .as_deref()
        .unwrap_or(&button.click_actions);
    if actions.is_empty() {
        return;
    }

    let locals_lock = RwLock::new(locals.clone());
    let act_ctx = ActionExecContext {
        app: &state.app,
        cfg: &cfg,
        registry: &state.registry,
        server,
        player,
        player_uuid,
        snapshot,
        locals: Some(&locals_lock),
        menu_id: &menu.id,
        button_id: Some(&button.id),
        click_seq: state.next_click_seq(),
    };
    let outcome = execute_actions(actions, &act_ctx).await;
    let updated_locals = locals_lock
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    apply_detached_action_outcome(
        state,
        server,
        player,
        player_uuid,
        menu,
        Some(&button.id),
        &updated_locals,
        raw_args,
        page,
        origin_mode,
        outcome,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn apply_detached_action_outcome(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    player_uuid: ExaUuid,
    menu: &Arc<CompiledMenu>,
    button_id: Option<&str>,
    locals: &HashMap<String, String>,
    raw_args: &[String],
    page: usize,
    origin_mode: MenuRenderMode,
    outcome: ActionOutcome,
) {
    match outcome {
        ActionOutcome::OpenMenu {
            menu_id: target,
            args,
        } => {
            state.push_nav_history(
                player_uuid,
                NavEntry {
                    menu_id: menu.id.clone(),
                    args: raw_args.to_vec(),
                    locals: locals.clone(),
                    page,
                    preview_mode: false,
                    locale_override: None,
                    render_override: Some(origin_mode),
                },
            );
            let opts = OpenMenuOptions {
                args,
                locals: locals.clone(),
                ..OpenMenuOptions::default()
            };
            report_open_menu_result(
                state,
                player,
                &target,
                open_menu_boxed(state, server, player, &target, opts).await,
            );
        }
        ActionOutcome::Back => {
            if let Some(prev) = state.pop_nav_history(player_uuid) {
                let opts = OpenMenuOptions {
                    args: prev.args,
                    locals: prev.locals,
                    preview_mode: prev.preview_mode,
                    locale_override: prev.locale_override,
                    render_override: prev.render_override,
                    page: prev.page,
                    run_open_hooks: false,
                };
                let _ = open_menu_boxed(state, server, player, &prev.menu_id, opts).await;
            }
        }
        ActionOutcome::NextPage => {
            let opts = OpenMenuOptions {
                args: raw_args.to_vec(),
                locals: locals.clone(),
                page: page.saturating_add(1),
                render_override: Some(origin_mode),
                run_open_hooks: false,
                ..OpenMenuOptions::default()
            };
            let _ = open_menu_boxed(state, server, player, &menu.id, opts).await;
        }
        ActionOutcome::PrevPage => {
            let opts = OpenMenuOptions {
                args: raw_args.to_vec(),
                locals: locals.clone(),
                page: page.saturating_sub(1),
                render_override: Some(origin_mode),
                run_open_hooks: false,
                ..OpenMenuOptions::default()
            };
            let _ = open_menu_boxed(state, server, player, &menu.id, opts).await;
        }
        ActionOutcome::Refresh => {
            let opts = OpenMenuOptions {
                args: raw_args.to_vec(),
                locals: locals.clone(),
                page,
                render_override: Some(origin_mode),
                run_open_hooks: false,
                ..OpenMenuOptions::default()
            };
            let _ = open_menu_boxed(state, server, player, &menu.id, opts).await;
        }
        ActionOutcome::OpenEnderChest => {
            player.open_ender_chest().await;
        }
        ActionOutcome::Delay {
            ticks, remaining, ..
        } => {
            schedule_delayed_actions(
                Arc::clone(state),
                player_uuid,
                DetachedFlowContext {
                    menu_id: menu.id.clone(),
                    button_id: button_id.map(str::to_owned),
                    locals: locals.clone(),
                    preview_mode: false,
                    locale_override: None,
                    origin_mode,
                    page,
                    raw_args: raw_args.to_vec(),
                },
                remaining,
                ticks,
            );
        }
        ActionOutcome::Prompt {
            timeout_secs,
            var_name,
            prompt_type,
            prompt_text,
            remaining,
        } => {
            start_prompt(
                Arc::clone(state),
                player,
                DetachedFlowContext {
                    menu_id: menu.id.clone(),
                    button_id: button_id.map(str::to_owned),
                    locals: locals.clone(),
                    preview_mode: false,
                    locale_override: None,
                    origin_mode,
                    page,
                    raw_args: raw_args.to_vec(),
                },
                timeout_secs,
                var_name,
                prompt_type,
                prompt_text,
                remaining,
            )
            .await;
        }
        ActionOutcome::Confirm {
            title,
            message,
            remaining,
        } => {
            open_confirm_flow(
                Arc::clone(state),
                server,
                player,
                DetachedFlowContext {
                    menu_id: menu.id.clone(),
                    button_id: button_id.map(str::to_owned),
                    locals: locals.clone(),
                    preview_mode: false,
                    locale_override: None,
                    origin_mode,
                    page,
                    raw_args: raw_args.to_vec(),
                },
                title,
                message,
                remaining,
            )
            .await;
        }
        ActionOutcome::Close => {
            if let Some(java) = player.as_java() {
                java.clear_dialog().await;
            }
        }
        ActionOutcome::Continue | ActionOutcome::Aborted => {}
    }
}

/// Отправляет диагностическую карточку кнопки для `/em preview` из Bedrock Form / Java Dialog.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_preview_inspection_detached(
    state: &Arc<ExaMenusState>,
    player: &Player,
    player_uuid: ExaUuid,
    menu: &CompiledMenu,
    slot: u32,
    btn: &CompiledButton,
    snapshot: &PlaceholderSnapshot,
    locale: &str,
) {
    let pfx = state.app.prefix();
    let header = state.app.i18n.tr(
        locale,
        "preview.inspect_header",
        &[
            ("menu", menu.id.as_str()),
            ("slot", &slot.to_string()),
            ("button", btn.id.as_str()),
            ("priority", &btn.priority.to_string()),
        ],
    );
    player.send_system_message(pfx.legacy(&header), false);

    let cfg = state.config();
    let balance_cache = FrameBalanceCache::new();
    let cond_ctx = ConditionEvalContext {
        player,
        player_uuid,
        snapshot,
        eco_cfg: &cfg.economy,
        button_cooldowns: &state.button_cooldowns,
        balance_cache: Some(&balance_cache),
    };

    if let Some(layers) = menu.slot_layers.get(&slot) {
        for layer in layers {
            let visible = match layer.view_requirement {
                Some(ref req) => evaluate_block(req, &cond_ctx).await,
                None => true,
            };
            let mark = if visible { "&a✔" } else { "&c✖" };
            let line = format!(
                "  {mark} &f{} &8(p:{}, mat:{}, frames:{})",
                layer.id,
                layer.priority,
                layer.material,
                layer.frames.len()
            );
            player.send_system_message(legacy(&line), false);
        }
    }

    if let Some(cd) = btn.cooldown {
        let cd_key = btn.cooldown_key(&menu.id);
        let rem = state
            .button_cooldowns
            .remaining(player_uuid, &cd_key)
            .map(format_duration_compact)
            .unwrap_or_else(|| "ready".to_owned());
        player.send_system_message(
            legacy(&format!(
                "  &7Cooldown: &e{} &8(key: &f{}&8, status: &a{}&8)",
                format_duration_compact(cd),
                cd_key,
                rem
            )),
            false,
        );
    }

    if !btn.click_actions.is_empty() {
        player.send_system_message(
            legacy(&format!(
                "  &7Actions ({}): &f{}",
                btn.click_actions.len(),
                btn.click_actions.join(" &8| &f")
            )),
            false,
        );
    }

    for act in &btn.click_actions {
        if let Ok(ParsedAction::OpenMenu { menu_id, .. }) = parse_action(act) {
            let link = clickable_command(
                &format!("  &d▸ Preview linked menu: &f{menu_id}"),
                &format!("/em preview {menu_id} {locale}"),
                false,
                None,
            );
            player.send_system_message(link, false);
            break;
        }
    }
}

fn send_cooldown_notice(
    state: &Arc<ExaMenusState>,
    player: &Player,
    locale: &str,
    default_locale: &str,
    btn: &CompiledButton,
    remaining: Duration,
    cd_snap: &PlaceholderSnapshot,
) {
    if let Some(ref custom_msg) = btn.cooldown_message {
        let text = cd_snap.apply(custom_msg.resolve(locale, default_locale));
        player.send_system_message(legacy(&text), false);
    } else {
        let rem_str = format_duration_compact(remaining);
        let msg = state
            .app
            .i18n
            .tr(locale, "button.on_cooldown", &[("cooldown", &rem_str)]);
        player.send_system_message(state.app.prefix().legacy(&msg), false);
    }
}

fn bind_menu_args(
    menu: &CompiledMenu,
    raw_args: &[String],
    locals: &mut HashMap<String, String>,
) -> bool {
    locals.insert("args_raw".to_owned(), raw_args.join(" "));
    locals.insert("args_count".to_owned(), raw_args.len().to_string());
    for (idx, val) in raw_args.iter().enumerate() {
        locals.insert(format!("arg_{}", idx + 1), val.clone());
    }

    for (idx, spec) in menu.args.iter().enumerate() {
        if let Some(provided) = raw_args.get(idx).filter(|s| !s.is_empty()) {
            locals.insert(spec.name.clone(), provided.clone());
            locals.insert(format!("arg_{}", spec.name), provided.clone());
        } else if let Some(ref default_val) = spec.default {
            locals.insert(spec.name.clone(), default_val.clone());
            locals.insert(format!("arg_{}", spec.name), default_val.clone());
        } else if spec.required {
            return false;
        } else {
            locals.insert(spec.name.clone(), String::new());
            locals.insert(format!("arg_{}", spec.name), String::new());
        }
    }

    true
}

async fn resolve_menu_snapshot(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    menu: &CompiledMenu,
    locals: &HashMap<String, String>,
) -> PlaceholderSnapshot {
    let mut keys: Vec<String> = menu.referenced_placeholders.clone();
    for local_key in locals.keys() {
        if !keys.contains(local_key) {
            keys.push(local_key.clone());
        }
    }
    if keys.is_empty() {
        return PlaceholderSnapshot::new();
    }
    let engine = state.placeholder_engine();
    let ctx = PlaceholderContext::for_player(player, server, locals);
    engine.resolve_keys(&ctx, &keys).await
}

/// Отображаемая в конкретном слоте кнопка (статическая или элемент пагинации).
struct DisplayedSlot {
    button: Arc<CompiledButton>,
    layer_count: usize,
    item_snapshot: Option<PlaceholderSnapshot>,
    item_locals: Option<HashMap<String, String>>,
}

/// Живой экран скомпилированного меню, реализующий `exa_core::gui::GuiScreen`.
struct CompiledMenuScreen {
    state: Arc<ExaMenusState>,
    menu: Arc<CompiledMenu>,
    snapshot: RwLock<PlaceholderSnapshot>,
    initial_render_done: AtomicBool,
    explicit_close_action: AtomicBool,
    /// Карта `slot -> DisplayedSlot` последнего кадра (для кликов и инкрементальной анимации).
    displayed_slots: RwLock<HashMap<u32, DisplayedSlot>>,
    locals: RwLock<HashMap<String, String>>,
    raw_args: Vec<String>,
    locale: String,
    default_locale: String,
    preview_mode: bool,
    render_override: Option<MenuRenderMode>,
    page: AtomicUsize,
    elapsed_ticks: AtomicU64,
    click_cooldown: Option<Duration>,
}

impl CompiledMenuScreen {
    fn snapshot_locals(&self) -> HashMap<String, String> {
        self.locals
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn current_nav_entry(&self) -> NavEntry {
        NavEntry {
            menu_id: self.menu.id.clone(),
            args: self.raw_args.clone(),
            locals: self.snapshot_locals(),
            page: self.page.load(Ordering::Relaxed),
            preview_mode: self.preview_mode,
            locale_override: if self.preview_mode {
                Some(self.locale.clone())
            } else {
                None
            },
            render_override: self.render_override,
        }
    }
}

impl GuiScreen for CompiledMenuScreen {
    fn screen_type(&self) -> Screen {
        self.menu.size.to_screen()
    }

    fn title(&self, _ctx: &GuiContext<'_>) -> TextComponent {
        let snap = self
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let raw_title = self.menu.title.resolve(&self.locale, &self.default_locale);
        let rendered = snap.apply(raw_title);
        if self.preview_mode {
            legacy(&format!("&d[PREVIEW:{}] &r{rendered}", self.locale))
        } else {
            legacy(&rendered)
        }
    }

    fn policy(&self) -> ClickPolicy {
        ClickPolicy::ReadOnly
    }

    fn click_cooldown(&self) -> Option<Duration> {
        self.click_cooldown
    }

    fn tick_interval(&self) -> Option<u64> {
        self.menu.tick_interval_ticks
    }

    async fn render(&self, ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)> {
        let refresh_placeholders = self.initial_render_done.swap(true, Ordering::AcqRel);
        let elapsed = self.elapsed_ticks.load(Ordering::Relaxed);
        self.render_frame(ctx, refresh_placeholders, elapsed).await
    }

    async fn on_tick(&self, ctx: &GuiContext<'_>) -> Option<Vec<(u32, GuiSlot)>> {
        let step = self.menu.tick_interval_ticks?;
        let elapsed = self.elapsed_ticks.fetch_add(step, Ordering::Relaxed) + step;

        let should_refresh = self
            .menu
            .update_interval_ticks
            .is_some_and(|iv| elapsed.is_multiple_of(iv));

        if should_refresh {
            return Some(self.render_frame(ctx, true, elapsed).await);
        }

        // Инкрементальный рендер: перерисовываем только анимированные и кулдаун-слоты без re-eval IPC!
        let mut updates = Vec::new();
        let snap = self
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let shown_guard = self
            .displayed_slots
            .read()
            .unwrap_or_else(PoisonError::into_inner);

        let mut slots_to_update: Vec<u32> = Vec::new();
        for &slot in &self.menu.animated_slots {
            if let Some(ds) = shown_guard.get(&slot)
                && ds.button.frames.len() > 1
                && elapsed.is_multiple_of(ds.button.frame_interval_ticks.max(1))
            {
                slots_to_update.push(slot);
            }
        }
        for &slot in &self.menu.cooldown_slots {
            if !slots_to_update.contains(&slot) && shown_guard.contains_key(&slot) {
                slots_to_update.push(slot);
            }
        }
        // Анимированные элементы пагинации
        if let Some(ref pag) = self.menu.pagination
            && pag.item_template.frames.len() > 1
            && elapsed.is_multiple_of(pag.item_template.frame_interval_ticks.max(1))
        {
            for &slot in &pag.content_slots {
                if !slots_to_update.contains(&slot) && shown_guard.contains_key(&slot) {
                    slots_to_update.push(slot);
                }
            }
        }

        if slots_to_update.is_empty() {
            return None;
        }

        for slot in slots_to_update {
            let Some(ds) = shown_guard.get(&slot) else {
                continue;
            };
            let base_snap = ds.item_snapshot.as_ref().unwrap_or(&snap);
            let btn_snap: Cow<'_, PlaceholderSnapshot> = if ds.button.has_cooldown_tracking() {
                let cd_key = ds.button.cooldown_key(&self.menu.id);
                let rem = self
                    .state
                    .button_cooldowns
                    .remaining(ctx.player_uuid, &cd_key);
                Cow::Owned(extend_snapshot_with_cooldown(base_snap, rem))
            } else {
                Cow::Borrowed(base_snap)
            };

            let frame = select_button_frame(&ds.button, elapsed);
            let mut spec = build_gui_item_spec(
                &ds.button,
                frame,
                &btn_snap,
                &self.locale,
                &self.default_locale,
            );
            if self.preview_mode {
                spec = append_preview_lore(spec, slot, &ds.button, ds.layer_count);
            }
            updates.push((slot, GuiSlot::Spec(spec)));
        }

        if updates.is_empty() {
            None
        } else {
            Some(updates)
        }
    }

    async fn on_click(&self, ctx: &GuiClickContext<'_>) -> ClickOutcome {
        if !ctx.is_top_inventory() {
            return ClickOutcome::Cancel;
        }
        let slot = ctx.raw_slot as u32;

        let clicked = {
            let map = self
                .displayed_slots
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            map.get(&slot).map(|ds| {
                (
                    Arc::clone(&ds.button),
                    ds.item_snapshot.clone(),
                    ds.item_locals.clone(),
                )
            })
        };

        let Some((btn, item_snap, item_locals)) = clicked else {
            return ClickOutcome::Cancel;
        };

        let base_snap = self
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let snap = item_snap.unwrap_or(base_snap);

        // В режиме `/em preview` клики не выполняют действия — инспектируем слот и слои приоритета.
        if self.preview_mode {
            send_preview_inspection_detached(
                &self.state,
                ctx.player,
                ctx.player_uuid,
                &self.menu,
                slot,
                &btn,
                &snap,
                &self.locale,
            )
            .await;
            return ClickOutcome::Cancel;
        }

        let cfg = self.state.config();

        // 1. Проверка персонального / группового кулдауна кнопки
        if let Some(cd_dur) = btn.cooldown {
            let bypassed = match btn.cooldown_bypass_permission {
                Some(ref perm) => ctx.player.has_permission(perm.clone()).await,
                None => false,
            };
            if !bypassed {
                let cd_key = btn.cooldown_key(&self.menu.id);
                if let Some(remaining) =
                    self.state.button_cooldowns.remaining(ctx.player_uuid, &cd_key)
                {
                    let cd_snap = extend_snapshot_with_cooldown(&snap, Some(remaining));
                    if !btn.cooldown_actions.is_empty() {
                        let act_ctx = ActionExecContext {
                            app: &self.state.app,
                            cfg: &cfg,
                            registry: &self.state.registry,
                            server: ctx.server,
                            player: ctx.player,
                            player_uuid: ctx.player_uuid,
                            snapshot: &cd_snap,
                            locals: Some(&self.locals),
                            menu_id: &self.menu.id,
                            button_id: Some(&btn.id),
                            click_seq: self.state.next_click_seq(),
                        };
                        let outcome = execute_actions(&btn.cooldown_actions, &act_ctx).await;
                        return self
                            .apply_click_action_outcome(ctx, &btn.id, item_locals.as_ref(), outcome)
                            .await;
                    }
                    send_cooldown_notice(
                        &self.state,
                        ctx.player,
                        &self.locale,
                        &self.default_locale,
                        &btn,
                        remaining,
                        &cd_snap,
                    );
                    return ClickOutcome::Cancel;
                }
                self.state
                    .button_cooldowns
                    .set(ctx.player_uuid, cd_key, cd_dur);
            }
        }

        // 2. Проверка условий клика (специфичных для типа клика или общих)
        if let Some(click_req) = select_click_requirement(&btn, ctx.click_type) {
            let balance_cache = FrameBalanceCache::new();
            let cond_ctx = ConditionEvalContext {
                player: ctx.player,
                player_uuid: ctx.player_uuid,
                snapshot: &snap,
                eco_cfg: &cfg.economy,
                button_cooldowns: &self.state.button_cooldowns,
                balance_cache: Some(&balance_cache),
            };
            if !evaluate_block(click_req, &cond_ctx).await {
                if !click_req.deny_actions.is_empty() {
                    let act_ctx = ActionExecContext {
                        app: &self.state.app,
                        cfg: &cfg,
                        registry: &self.state.registry,
                        server: ctx.server,
                        player: ctx.player,
                        player_uuid: ctx.player_uuid,
                        snapshot: &snap,
                        locals: Some(&self.locals),
                        menu_id: &self.menu.id,
                        button_id: Some(&btn.id),
                        click_seq: self.state.next_click_seq(),
                    };
                    let outcome = execute_actions(&click_req.deny_actions, &act_ctx).await;
                    return self
                        .apply_click_action_outcome(ctx, &btn.id, item_locals.as_ref(), outcome)
                        .await;
                }
                return ClickOutcome::Cancel;
            }
        }

        let actions = select_click_actions(&btn, ctx.click_type);
        if actions.is_empty() {
            return ClickOutcome::Cancel;
        }

        let act_ctx = ActionExecContext {
            app: &self.state.app,
            cfg: &cfg,
            registry: &self.state.registry,
            server: ctx.server,
            player: ctx.player,
            player_uuid: ctx.player_uuid,
            snapshot: &snap,
            locals: Some(&self.locals),
            menu_id: &self.menu.id,
            button_id: Some(&btn.id),
            click_seq: self.state.next_click_seq(),
        };
        let outcome = execute_actions(actions, &act_ctx).await;
        self.apply_click_action_outcome(ctx, &btn.id, item_locals.as_ref(), outcome)
            .await
    }

    async fn on_close(&self, ctx: &GuiCloseContext<'_>) {
        let is_explicit_close = self.explicit_close_action.swap(false, Ordering::AcqRel);
        // Снимаем трекинг активного GUI, если игрок закрыл окно/вышел или был явный [close].
        if matches!(
            ctx.reason,
            GuiCloseReason::PlayerClosed | GuiCloseReason::PlayerDisconnected
        ) || is_explicit_close
        {
            self.state.untrack_active_gui(ctx.player_uuid);
        }
        if matches!(
            ctx.reason,
            GuiCloseReason::PlayerClosed | GuiCloseReason::PlayerDisconnected
        ) {
            let mut nav = self
                .state
                .nav_history
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            nav.remove(&ctx.player_uuid);
        }

        let should_run_close = matches!(ctx.reason, GuiCloseReason::PlayerClosed)
            || (matches!(ctx.reason, GuiCloseReason::Programmatic) && is_explicit_close);

        if self.preview_mode || !should_run_close || self.menu.close_actions.is_empty() {
            return;
        }
        let Some(player) = ctx.server.get_player_by_uuid(ctx.player_uuid.to_wit()) else {
            return;
        };
        let snap = self
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let locals = self.snapshot_locals();
        run_close_actions_for_player(
            &self.state,
            ctx.server,
            &player,
            ctx.player_uuid,
            &self.menu,
            &snap,
            &locals,
        )
        .await;
    }
}

impl CompiledMenuScreen {
    async fn render_frame(
        &self,
        ctx: &GuiContext<'_>,
        refresh_placeholders: bool,
        elapsed_ticks: u64,
    ) -> Vec<(u32, GuiSlot)> {
        let Some(player) = ctx.server.get_player_by_uuid(ctx.player_uuid.to_wit()) else {
            return Vec::new();
        };

        let current_page = self.page.load(Ordering::Relaxed);
        let mut locals = self.snapshot_locals();
        let clamped_page = inject_pagination_locals(&self.menu, ctx.server, current_page, &mut locals);
        if clamped_page != current_page {
            self.page.store(clamped_page, Ordering::Relaxed);
        }
        {
            let mut guard = self
                .locals
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *guard = locals.clone();
        }

        let snap = if refresh_placeholders {
            let fresh =
                resolve_menu_snapshot(&self.state, ctx.server, &player, &self.menu, &locals)
                    .await;
            let mut guard = self
                .snapshot
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *guard = fresh.clone();
            fresh
        } else {
            self.snapshot
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };

        let cfg = self.state.config();
        let balance_cache = FrameBalanceCache::new();
        let cond_ctx = ConditionEvalContext {
            player: &player,
            player_uuid: ctx.player_uuid,
            snapshot: &snap,
            eco_cfg: &cfg.economy,
            button_cooldowns: &self.state.button_cooldowns,
            balance_cache: Some(&balance_cache),
        };

        let mut rendered_by_slot: BTreeMap<u32, GuiSlot> = BTreeMap::new();
        let mut shown: HashMap<u32, DisplayedSlot> =
            HashMap::with_capacity(self.menu.slot_layers.len());

        for (&slot, layers) in &self.menu.slot_layers {
            let mut chosen: Option<&Arc<CompiledButton>> = None;
            for btn in layers {
                if let Some(ref view_req) = btn.view_requirement
                    && !evaluate_block(view_req, &cond_ctx).await
                {
                    continue;
                }
                chosen = Some(btn);
                break;
            }

            if let Some(btn) = chosen {
                let btn_snap: Cow<'_, PlaceholderSnapshot> = if btn.has_cooldown_tracking() {
                    let cd_key = btn.cooldown_key(&self.menu.id);
                    let rem = self
                        .state
                        .button_cooldowns
                        .remaining(ctx.player_uuid, &cd_key);
                    Cow::Owned(extend_snapshot_with_cooldown(&snap, rem))
                } else {
                    Cow::Borrowed(&snap)
                };

                let frame = select_button_frame(btn, elapsed_ticks);
                let mut spec = build_gui_item_spec(
                    btn,
                    frame,
                    &btn_snap,
                    &self.locale,
                    &self.default_locale,
                );
                if self.preview_mode {
                    spec = append_preview_lore(spec, slot, btn, layers.len());
                }
                rendered_by_slot.insert(slot, GuiSlot::Spec(spec));
                shown.insert(
                    slot,
                    DisplayedSlot {
                        button: Arc::clone(btn),
                        layer_count: layers.len(),
                        item_snapshot: None,
                        item_locals: None,
                    },
                );
            }
        }

        // Рендер элементов текущей страницы пагинации
        if let Some(ref pag) = self.menu.pagination {
            for (slot, maybe_vars) in collect_page_items(pag, ctx.server, clamped_page) {
                if let Some(vars) = maybe_vars {
                    let item_snap = extend_snapshot_with_vars(&snap, &vars);
                    if let Some(ref view_req) = pag.item_template.view_requirement {
                        let item_cond_ctx = ConditionEvalContext {
                            player: &player,
                            player_uuid: ctx.player_uuid,
                            snapshot: &item_snap,
                            eco_cfg: &cfg.economy,
                            button_cooldowns: &self.state.button_cooldowns,
                            balance_cache: Some(&balance_cache),
                        };
                        if !evaluate_block(view_req, &item_cond_ctx).await {
                            continue;
                        }
                    }

                    let btn_snap: Cow<'_, PlaceholderSnapshot> =
                        if pag.item_template.has_cooldown_tracking() {
                            let cd_key = pag.item_template.cooldown_key(&self.menu.id);
                            let rem = self
                                .state
                                .button_cooldowns
                                .remaining(ctx.player_uuid, &cd_key);
                            Cow::Owned(extend_snapshot_with_cooldown(&item_snap, rem))
                        } else {
                            Cow::Borrowed(&item_snap)
                        };

                    let frame = select_button_frame(&pag.item_template, elapsed_ticks);
                    let mut spec = build_gui_item_spec(
                        &pag.item_template,
                        frame,
                        &btn_snap,
                        &self.locale,
                        &self.default_locale,
                    );
                    if self.preview_mode {
                        spec = append_preview_lore(spec, slot, &pag.item_template, 1);
                    }
                    rendered_by_slot.insert(slot, GuiSlot::Spec(spec));
                    shown.insert(
                        slot,
                        DisplayedSlot {
                            button: Arc::clone(&pag.item_template),
                            layer_count: 1,
                            item_snapshot: Some(item_snap),
                            item_locals: Some(vars),
                        },
                    );
                } else if let Some(ref empty_btn) = pag.empty_slot {
                    let frame = select_button_frame(empty_btn, elapsed_ticks);
                    let spec = build_gui_item_spec(
                        empty_btn,
                        frame,
                        &snap,
                        &self.locale,
                        &self.default_locale,
                    );
                    rendered_by_slot.insert(slot, GuiSlot::Spec(spec));
                } else {
                    rendered_by_slot.remove(&slot);
                    shown.remove(&slot);
                }
            }
        }

        {
            let mut map = self
                .displayed_slots
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *map = shown;
        }

        rendered_by_slot.into_iter().collect()
    }

    async fn apply_click_action_outcome(
        &self,
        ctx: &GuiClickContext<'_>,
        button_id: &str,
        item_locals: Option<&HashMap<String, String>>,
        outcome: ActionOutcome,
    ) -> ClickOutcome {
        let mut effective_locals = self.snapshot_locals();
        if let Some(extra) = item_locals {
            effective_locals.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
        }

        match outcome {
            ActionOutcome::Continue | ActionOutcome::Aborted => ClickOutcome::Cancel,
            ActionOutcome::Refresh => ClickOutcome::CancelAndRefresh,
            ActionOutcome::NextPage => {
                self.page.fetch_add(1, Ordering::Relaxed);
                ClickOutcome::CancelAndRefresh
            }
            ActionOutcome::PrevPage => {
                let cur = self.page.load(Ordering::Relaxed);
                if cur > 0 {
                    self.page.store(cur - 1, Ordering::Relaxed);
                }
                ClickOutcome::CancelAndRefresh
            }
            ActionOutcome::Close => {
                self.explicit_close_action.store(true, Ordering::Release);
                ClickOutcome::Close
            }
            ActionOutcome::Back => {
                let Some(prev) = self.state.pop_nav_history(ctx.player_uuid) else {
                    self.explicit_close_action.store(true, Ordering::Release);
                    return ClickOutcome::Close;
                };
                let next_opts = OpenMenuOptions {
                    args: prev.args,
                    locals: prev.locals,
                    preview_mode: prev.preview_mode,
                    locale_override: prev.locale_override,
                    render_override: prev.render_override,
                    page: prev.page,
                    run_open_hooks: false,
                };
                self.transition_to_menu(ctx, &prev.menu_id, next_opts, false)
                    .await
            }
            ActionOutcome::OpenMenu { menu_id, args } => {
                let next_opts = OpenMenuOptions {
                    args,
                    locals: effective_locals,
                    preview_mode: self.preview_mode,
                    locale_override: if self.preview_mode {
                        Some(self.locale.clone())
                    } else {
                        None
                    },
                    render_override: None,
                    page: 0,
                    run_open_hooks: true,
                };
                self.transition_to_menu(ctx, &menu_id, next_opts, true).await
            }
            ActionOutcome::OpenEnderChest => {
                let uuid = ctx.player_uuid;
                let _ = scheduler::schedule_delayed_task(1, move |srv| async move {
                    if let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) {
                        p.open_ender_chest().await;
                    }
                });
                ClickOutcome::Close
            }
            ActionOutcome::Delay {
                ticks,
                remaining,
                refresh_before_delay,
            } => {
                schedule_delayed_actions(
                    Arc::clone(&self.state),
                    ctx.player_uuid,
                    self.detached_flow_ctx(Some(button_id.to_owned()), effective_locals),
                    remaining,
                    ticks,
                );
                if refresh_before_delay {
                    ClickOutcome::CancelAndRefresh
                } else {
                    ClickOutcome::Cancel
                }
            }
            ActionOutcome::Prompt {
                timeout_secs,
                var_name,
                prompt_type,
                prompt_text,
                remaining,
            } => {
                start_prompt(
                    Arc::clone(&self.state),
                    ctx.player,
                    self.detached_flow_ctx(Some(button_id.to_owned()), effective_locals),
                    timeout_secs,
                    var_name,
                    prompt_type,
                    prompt_text,
                    remaining,
                )
                .await;
                ClickOutcome::Close
            }
            ActionOutcome::Confirm {
                title,
                message,
                remaining,
            } => {
                let flow_ctx = self.detached_flow_ctx(Some(button_id.to_owned()), effective_locals);
                open_confirm_flow(
                    Arc::clone(&self.state),
                    ctx.server,
                    ctx.player,
                    flow_ctx,
                    title,
                    message,
                    remaining,
                )
                .await;
                ClickOutcome::Cancel
            }
        }
    }

    fn detached_flow_ctx(
        &self,
        button_id: Option<String>,
        locals: HashMap<String, String>,
    ) -> DetachedFlowContext {
        DetachedFlowContext {
            menu_id: self.menu.id.clone(),
            button_id,
            locals,
            preview_mode: self.preview_mode,
            locale_override: if self.preview_mode {
                Some(self.locale.clone())
            } else {
                None
            },
            origin_mode: MenuRenderMode::Inventory,
            page: self.page.load(Ordering::Relaxed),
            raw_args: self.raw_args.clone(),
        }
    }

    async fn transition_to_menu(
        &self,
        ctx: &GuiClickContext<'_>,
        target_menu_id: &str,
        next_opts: OpenMenuOptions,
        push_history: bool,
    ) -> ClickOutcome {
        match prepare_menu_data(&self.state, ctx.server, ctx.player, target_menu_id, next_opts)
            .await
        {
            PrepareResult::Ready(prepared) => {
                if push_history {
                    self.state
                        .push_nav_history(ctx.player_uuid, self.current_nav_entry());
                }

                let effective_mode = prepared
                    .render_override
                    .unwrap_or(prepared.menu.render_mode);
                let is_java = ctx.player.as_java().is_some();
                let is_bedrock = ctx.player.as_bedrock().is_some();
                let auto_bedrock = self.state.config().bedrock.auto_render_forms;
                let wants_non_gui = (is_java && effective_mode == MenuRenderMode::JavaDialog)
                    || (is_bedrock
                        && (matches!(
                            effective_mode,
                            MenuRenderMode::BedrockForm | MenuRenderMode::JavaDialog
                        ) || (effective_mode == MenuRenderMode::Auto
                            && prepared.menu.bedrock.enabled.unwrap_or(auto_bedrock))));

                if wants_non_gui {
                    // Закрываем текущий сундук и через 2 тика диспатчим уже подготовленные данные
                    // БЕЗ повторного вызова open_requirement / open_actions (и без гонки CloseContainer -> ShowDialog).
                    let st = Arc::clone(&self.state);
                    let uuid = ctx.player_uuid;
                    let prepared_box = prepared;
                    let _ = scheduler::schedule_delayed_task(2, move |srv| async move {
                        if let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) {
                            dispatch_prepared_menu(&st, &srv, &p, *prepared_box).await;
                        }
                    });
                    ClickOutcome::Close
                } else {
                    self.state.track_active_gui(
                        ctx.player_uuid,
                        ActiveGuiSession {
                            menu_id: prepared.menu.id.clone(),
                            args: prepared.args.clone(),
                            locals: prepared.locals.clone(),
                            page: prepared.page,
                            preview_mode: prepared.preview_mode,
                            locale_override: if prepared.preview_mode {
                                Some(prepared.locale.clone())
                            } else {
                                None
                            },
                            render_override: prepared.render_override,
                        },
                    );
                    ClickOutcome::reopen(build_compiled_screen(&self.state, *prepared))
                }
            }
            PrepareResult::NotFound => {
                let msg = self.state.app.i18n.tr(
                    &self.locale,
                    "cmd.menu_not_found",
                    &[("menu", target_menu_id)],
                );
                ctx.player
                    .send_system_message(self.state.app.prefix().legacy(&msg), false);
                ClickOutcome::Cancel
            }
            PrepareResult::NoPermission => {
                let msg = self.state.app.i18n.tr(
                    &self.locale,
                    "cmd.no_menu_permission",
                    &[("menu", target_menu_id)],
                );
                ctx.player
                    .send_system_message(self.state.app.prefix().legacy(&msg), false);
                ClickOutcome::Cancel
            }
            PrepareResult::MissingArgs(usage) => {
                let msg = self.state.app.i18n.tr(
                    &self.locale,
                    "cmd.missing_args",
                    &[("menu", target_menu_id), ("usage", usage.as_str())],
                );
                ctx.player
                    .send_system_message(self.state.app.prefix().legacy(&msg), false);
                ClickOutcome::Cancel
            }
            PrepareResult::Denied | PrepareResult::Aborted => ClickOutcome::Cancel,
        }
    }
}

async fn handle_background_outcome(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    player_uuid: ExaUuid,
    flow: DetachedFlowContext,
    outcome: ActionOutcome,
) {
    match outcome {
        ActionOutcome::Delay {
            ticks, remaining, ..
        } => {
            schedule_delayed_actions(Arc::clone(state), player_uuid, flow, remaining, ticks);
        }
        ActionOutcome::Prompt {
            timeout_secs,
            var_name,
            prompt_type,
            prompt_text,
            remaining,
        } => {
            start_prompt(
                Arc::clone(state),
                player,
                flow,
                timeout_secs,
                var_name,
                prompt_type,
                prompt_text,
                remaining,
            )
            .await;
        }
        ActionOutcome::Confirm {
            title,
            message,
            remaining,
        } => {
            open_confirm_flow(
                Arc::clone(state),
                server,
                player,
                flow,
                title,
                message,
                remaining,
            )
            .await;
        }
        ActionOutcome::Continue
        | ActionOutcome::Refresh
        | ActionOutcome::Close
        | ActionOutcome::Back
        | ActionOutcome::NextPage
        | ActionOutcome::PrevPage
        | ActionOutcome::OpenMenu { .. }
        | ActionOutcome::OpenEnderChest
        | ActionOutcome::Aborted => {}
    }
}

/// Открывает нативное подтверждение `[confirm]`:
/// - Bedrock -> `BedrockModalForm`
/// - Java Dialog -> `DialogType::Confirmation`
/// - Java Chest GUI -> `exa_core::gui::ConfirmScreen`
async fn open_confirm_flow(
    state: Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    flow: DetachedFlowContext,
    title_opt: Option<String>,
    message: String,
    remaining: Vec<String>,
) {
    let locale = flow
        .locale_override
        .clone()
        .unwrap_or_else(|| state.app.player_langs.resolve_for_player(player));
    let title = title_opt.unwrap_or_else(|| state.app.i18n.tr(&locale, "confirm.default_title", &[]));
    let confirm_btn = state.app.i18n.tr(&locale, "confirm.yes", &[]);
    let cancel_btn = state.app.i18n.tr(&locale, "confirm.no", &[]);

    type ConfirmCb = Arc<dyn Fn(ExaUuid, Server) -> LocalBoxFuture<'static, ()> + Send + Sync>;

    let st_yes = Arc::clone(&state);
    let flow_yes = flow.clone();
    let rem_yes = remaining.clone();
    let on_confirm: ConfirmCb = Arc::new(move |uuid: ExaUuid, srv: Server| {
        let st = Arc::clone(&st_yes);
        let fl = flow_yes.clone();
        let rem = rem_yes.clone();
        Box::pin(async move {
            let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) else {
                return;
            };
            run_detached_actions(st, srv, p, uuid, fl, rem).await;
        }) as LocalBoxFuture<'static, ()>
    });

    let st_no = Arc::clone(&state);
    let on_cancel: ConfirmCb = Arc::new(move |uuid: ExaUuid, srv: Server| {
        let st = Arc::clone(&st_no);
        Box::pin(async move {
            let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) else {
                return;
            };
            let loc = st.app.player_langs.resolve_for_player(&p);
            let msg = st.app.i18n.tr(&loc, "confirm.cancelled", &[]);
            p.send_system_message(st.app.prefix().legacy(&msg), false);
        }) as LocalBoxFuture<'static, ()>
    });

    // 1. Bedrock -> ModalForm
    if player.as_bedrock().is_some()
        && open_bedrock_confirm_form(
            &state,
            player,
            title.clone(),
            message.clone(),
            confirm_btn.clone(),
            cancel_btn.clone(),
            Arc::clone(&on_confirm),
            Arc::clone(&on_cancel),
        )
        .await
    {
        return;
    }

    // 2. Java Dialog origin -> native Confirmation Dialog
    if player.as_java().is_some()
        && flow.origin_mode == MenuRenderMode::JavaDialog
        && open_java_confirm_dialog(
            &state,
            player,
            &title,
            &message,
            &confirm_btn,
            &cancel_btn,
            Arc::clone(&on_confirm),
            Arc::clone(&on_cancel),
        )
        .await
    {
        return;
    }

    // 3. Chest GUI -> exa_core::gui::ConfirmScreen
    if let Some(gui) = state.app.gui() {
        let prompt_item = GuiItemSpec::new("minecraft:paper", 1)
            .name(title.clone())
            .lore(message.split('\n').map(str::to_owned).collect::<Vec<_>>());
        let yes_item = GuiItemSpec::new("minecraft:lime_concrete", 1).name(confirm_btn);
        let no_item = GuiItemSpec::new("minecraft:red_concrete", 1).name(cancel_btn);

        let st_gui_yes = Arc::clone(&state);
        let flow_gui_yes = flow;
        let rem_gui_yes = remaining;

        let st_gui_no = Arc::clone(&state);

        let screen = ConfirmScreen::new(title, prompt_item)
            .confirm_item(yes_item)
            .cancel_item(no_item)
            .on_confirm(move |cctx| {
                let st = Arc::clone(&st_gui_yes);
                let fl = flow_gui_yes.clone();
                let rem = rem_gui_yes.clone();
                let uuid = cctx.player_uuid;
                Box::pin(async move {
                    let _ = scheduler::schedule_delayed_task(1, move |srv| async move {
                        if let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) {
                            run_detached_actions(st, srv, p, uuid, fl, rem).await;
                        }
                    });
                    ClickOutcome::Close
                })
            })
            .on_cancel(move |cctx| {
                let st = Arc::clone(&st_gui_no);
                Box::pin(async move {
                    let loc = st.app.player_langs.resolve_for_player(cctx.player);
                    let msg = st.app.i18n.tr(&loc, "confirm.cancelled", &[]);
                    cctx.player
                        .send_system_message(st.app.prefix().legacy(&msg), false);
                    ClickOutcome::Close
                })
            });

        gui.open(server, player, screen).await;
    }
}

/// Запускает ввод значения для `[prompt]`:
/// - Bedrock -> нативная `BedrockCustomForm` с полем ввода
/// - Java -> `ChatPromptManager` с валидацией `PromptType`
#[allow(clippy::too_many_arguments)]
async fn start_prompt(
    state: Arc<ExaMenusState>,
    player: &Player,
    flow: DetachedFlowContext,
    timeout_secs: u64,
    var_name: Option<String>,
    prompt_type: PromptType,
    prompt_text: String,
    remaining: Vec<String>,
) {
    let locale = flow
        .locale_override
        .clone()
        .unwrap_or_else(|| state.app.player_langs.resolve_for_player(player));

    // На Bedrock используем нативную CustomForm с полем ввода вместо чата!
    if player.as_bedrock().is_some() {
        let title = state.app.i18n.tr(&locale, "prompt.form_title", &[]);
        let placeholder = state.app.i18n.tr(&locale, "prompt.form_placeholder", &[]);
        let st_cb = Arc::clone(&state);
        let flow_cb = flow.clone();
        let v_name = var_name.clone();
        let rem_cb = remaining.clone();

        let opened = open_bedrock_prompt_form(
            &state,
            player,
            title,
            prompt_text.clone(),
            placeholder,
            Arc::new(move |uuid, srv, maybe_val| {
                let st = Arc::clone(&st_cb);
                let mut next_flow = flow_cb.clone();
                let var = v_name.clone();
                let rem = rem_cb.clone();
                Box::pin(async move {
                    let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) else {
                        return;
                    };
                    let Some(raw_input) = maybe_val else {
                        let loc = st.app.player_langs.resolve_for_player(&p);
                        let msg = st.app.i18n.tr(&loc, "prompt.cancelled", &[]);
                        p.send_system_message(st.app.prefix().legacy(&msg), false);
                        return;
                    };
                    match validate_prompt_input(&raw_input, prompt_type, &srv) {
                        Ok(valid) => {
                            next_flow.locals.insert("input".to_owned(), valid.clone());
                            if let Some(custom_var) = var {
                                next_flow.locals.insert(custom_var, valid);
                            }
                            if !rem.is_empty() {
                                run_detached_actions(st, srv, p, uuid, next_flow, rem).await;
                            }
                        }
                        Err(err_key) => {
                            let loc = st.app.player_langs.resolve_for_player(&p);
                            let msg = st.app.i18n.tr(&loc, err_key, &[("input", raw_input.trim())]);
                            p.send_system_message(st.app.prefix().legacy(&msg), false);
                        }
                    }
                }) as LocalBoxFuture<'static, ()>
            }),
        )
        .await;
        if opened {
            return;
        }
    }

    let Some(gui) = state.app.gui() else {
        return;
    };

    let cancel_hint = state.app.i18n.tr(&locale, "prompt.cancel_hint", &[]);
    let full_prompt = format!("{prompt_text} {cancel_hint}");

    let state_in = Arc::clone(&state);
    let state_cancel = Arc::clone(&state);

    let req = PromptRequest::new(player, full_prompt, timeout_secs, move |pctx| {
        let st = Arc::clone(&state_in);
        let mut next_flow = flow.clone();
        let v_name = var_name.clone();
        let rem_actions = remaining.clone();

        async move {
            let Some(p) = pctx.player() else {
                return;
            };
            let raw_reply = pctx.message.trim().to_owned();
            let valid = match validate_prompt_input(&raw_reply, prompt_type, &pctx.server) {
                Ok(v) => v,
                Err(err_key) => {
                    let loc = st.app.player_langs.resolve_for_player(&p);
                    let msg = st.app.i18n.tr(&loc, err_key, &[("input", &raw_reply)]);
                    p.send_system_message(st.app.prefix().legacy(&msg), false);
                    return;
                }
            };

            next_flow.locals.insert("input".to_owned(), valid.clone());
            if let Some(custom_var) = v_name {
                next_flow.locals.insert(custom_var, valid);
            }

            if rem_actions.is_empty() {
                return;
            }

            run_detached_actions(st, pctx.server, p, pctx.player_uuid, next_flow, rem_actions)
                .await;
        }
    })
    .on_cancel(move |cctx| {
        let st = Arc::clone(&state_cancel);
        async move {
            let key = match cctx.reason {
                PromptCancelReason::CancelledByWord => "prompt.cancelled",
                PromptCancelReason::Timeout => "prompt.timeout",
                PromptCancelReason::PlayerLeft | PromptCancelReason::Replaced => return,
            };
            if let Some(srv) = cctx.server
                && let Some(p) = srv.get_player_by_uuid(cctx.player_uuid.to_wit())
            {
                let loc = st.app.player_langs.resolve_for_player(&p);
                let msg = st.app.i18n.tr(&loc, key, &[]);
                p.send_system_message(st.app.prefix().legacy(&msg), false);
            }
        }
    });

    gui.prompts().ask(req).await;
}

fn schedule_delayed_actions(
    state: Arc<ExaMenusState>,
    player_uuid: ExaUuid,
    flow: DetachedFlowContext,
    actions: Vec<String>,
    ticks: u64,
) {
    let delay = ticks.max(1);
    let _ = scheduler::schedule_delayed_task(delay, move |server| async move {
        let Some(player) = server.get_player_by_uuid(player_uuid.to_wit()) else {
            return;
        };
        run_detached_actions(state, server, player, player_uuid, flow, actions).await;
    });
}

fn run_detached_actions(
    state: Arc<ExaMenusState>,
    server: Server,
    player: Player,
    player_uuid: ExaUuid,
    mut flow: DetachedFlowContext,
    actions: Vec<String>,
) -> LocalBoxFuture<'static, ()> {
    Box::pin(async move {
        let engine = state.placeholder_engine();
        let p_ctx = PlaceholderContext::for_player(&player, &server, &flow.locals);
        let snap = engine
            .resolve_texts(&p_ctx, actions.iter().map(String::as_str))
            .await;

        let cfg = state.config();
        let locals_lock = RwLock::new(flow.locals.clone());
        let act_ctx = ActionExecContext {
            app: &state.app,
            cfg: &cfg,
            registry: &state.registry,
            server: &server,
            player: &player,
            player_uuid,
            snapshot: &snap,
            locals: Some(&locals_lock),
            menu_id: &flow.menu_id,
            button_id: flow.button_id.as_deref(),
            click_seq: state.next_click_seq(),
        };

        let outcome = execute_actions(&actions, &act_ctx).await;
        flow.locals = locals_lock
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);

        match outcome {
            ActionOutcome::OpenMenu {
                menu_id: target,
                args,
            } => {
                let opts = OpenMenuOptions {
                    args,
                    locals: flow.locals,
                    preview_mode: flow.preview_mode,
                    locale_override: flow.locale_override,
                    render_override: None,
                    page: 0,
                    run_open_hooks: true,
                };
                report_open_menu_result(
                    &state,
                    &player,
                    &target,
                    open_menu(&state, &server, &player, &target, opts).await,
                );
            }
            ActionOutcome::Back => {
                if let Some(prev) = state.pop_nav_history(player_uuid) {
                    let opts = OpenMenuOptions {
                        args: prev.args,
                        locals: prev.locals,
                        preview_mode: prev.preview_mode,
                        locale_override: prev.locale_override,
                        render_override: prev.render_override,
                        page: prev.page,
                        run_open_hooks: false,
                    };
                    let _ = open_menu(&state, &server, &player, &prev.menu_id, opts).await;
                }
            }
            ActionOutcome::NextPage => {
                let opts = OpenMenuOptions {
                    args: flow.raw_args,
                    locals: flow.locals,
                    preview_mode: flow.preview_mode,
                    locale_override: flow.locale_override,
                    render_override: Some(flow.origin_mode),
                    page: flow.page.saturating_add(1),
                    run_open_hooks: false,
                };
                let _ = open_menu(&state, &server, &player, &flow.menu_id, opts).await;
            }
            ActionOutcome::PrevPage => {
                let opts = OpenMenuOptions {
                    args: flow.raw_args,
                    locals: flow.locals,
                    preview_mode: flow.preview_mode,
                    locale_override: flow.locale_override,
                    render_override: Some(flow.origin_mode),
                    page: flow.page.saturating_sub(1),
                    run_open_hooks: false,
                };
                let _ = open_menu(&state, &server, &player, &flow.menu_id, opts).await;
            }
            ActionOutcome::Close => {
                if let Some(gui) = state.app.gui() {
                    gui.close_player(&server, player_uuid).await;
                } else {
                    player.close_inventory().await;
                }
                if let Some(java) = player.as_java() {
                    java.clear_dialog().await;
                }
            }
            ActionOutcome::OpenEnderChest => {
                player.open_ender_chest().await;
            }
            ActionOutcome::Refresh => {
                if let Some(gui) = state.app.gui()
                    && gui.refresh(&server, player_uuid).await
                {
                    return;
                }
                let opts = OpenMenuOptions {
                    args: flow.raw_args,
                    locals: flow.locals,
                    preview_mode: flow.preview_mode,
                    locale_override: flow.locale_override,
                    render_override: Some(flow.origin_mode),
                    page: flow.page,
                    run_open_hooks: false,
                };
                let _ = open_menu(&state, &server, &player, &flow.menu_id, opts).await;
            }
            ActionOutcome::Delay {
                ticks: next_ticks,
                remaining,
                ..
            } => {
                schedule_delayed_actions(state, player_uuid, flow, remaining, next_ticks);
            }
            ActionOutcome::Prompt {
                timeout_secs,
                var_name,
                prompt_type,
                prompt_text,
                remaining,
            } => {
                start_prompt(
                    state,
                    &player,
                    flow,
                    timeout_secs,
                    var_name,
                    prompt_type,
                    prompt_text,
                    remaining,
                )
                .await;
            }
            ActionOutcome::Confirm {
                title,
                message,
                remaining,
            } => {
                open_confirm_flow(state, &server, &player, flow, title, message, remaining).await;
            }
            ActionOutcome::Continue | ActionOutcome::Aborted => {}
        }
    })
}

fn report_open_menu_result(
    state: &Arc<ExaMenusState>,
    player: &Player,
    target: &str,
    status: OpenMenuStatus,
) {
    match status {
        OpenMenuStatus::NotFound => {
            let loc = state.app.player_langs.resolve_for_player(player);
            let msg = state
                .app
                .i18n
                .tr(&loc, "cmd.menu_not_found", &[("menu", target)]);
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::NoPermission => {
            let loc = state.app.player_langs.resolve_for_player(player);
            let msg = state
                .app
                .i18n
                .tr(&loc, "cmd.no_menu_permission", &[("menu", target)]);
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::MissingArgs { usage } => {
            let loc = state.app.player_langs.resolve_for_player(player);
            let msg = state
                .app
                .i18n
                .tr(&loc, "cmd.missing_args", &[("menu", target), ("usage", &usage)]);
            player.send_system_message(state.app.prefix().legacy(&msg), false);
        }
        OpenMenuStatus::Opened | OpenMenuStatus::DeniedByRequirement | OpenMenuStatus::Aborted => {}
    }
}

pub(crate) fn extend_snapshot_with_cooldown(
    base: &PlaceholderSnapshot,
    remaining: Option<Duration>,
) -> PlaceholderSnapshot {
    let mut copy = base.clone();
    match remaining {
        Some(dur) => {
            copy.insert("cooldown", format_duration_compact(dur));
            copy.insert("cooldown_secs", dur.as_secs().max(1).to_string());
            copy.insert("on_cooldown", "true");
        }
        None => {
            copy.insert("cooldown", "0s");
            copy.insert("cooldown_secs", "0");
            copy.insert("on_cooldown", "false");
        }
    }
    copy
}

fn select_button_frame(btn: &CompiledButton, elapsed_ticks: u64) -> Option<&CompiledButtonFrame> {
    if btn.frames.is_empty() {
        return None;
    }
    let interval = btn.frame_interval_ticks.max(1);
    let idx = ((elapsed_ticks / interval) as usize) % btn.frames.len();
    btn.frames.get(idx)
}

fn select_click_requirement(
    btn: &CompiledButton,
    click: ClickType,
) -> Option<&RequirementBlock> {
    let specific = match click {
        ClickType::Left => btn.left_click_requirement.as_ref(),
        ClickType::Right => btn.right_click_requirement.as_ref(),
        ClickType::ShiftLeft => btn.shift_left_click_requirement.as_ref(),
        ClickType::ShiftRight => btn.shift_right_click_requirement.as_ref(),
        ClickType::Middle => btn.middle_click_requirement.as_ref(),
        _ => None,
    };
    specific.or(btn.click_requirement.as_ref())
}

fn select_click_actions(btn: &CompiledButton, click: ClickType) -> &[String] {
    let specific = match click {
        ClickType::Left => btn.left_click_actions.as_deref(),
        ClickType::Right => btn.right_click_actions.as_deref(),
        ClickType::ShiftLeft => btn.shift_left_click_actions.as_deref(),
        ClickType::ShiftRight => btn.shift_right_click_actions.as_deref(),
        ClickType::Middle => btn.middle_click_actions.as_deref(),
        _ => None,
    };
    specific.unwrap_or(&btn.click_actions)
}

/// Строит `GuiItemSpec` из скомпилированной кнопки/шаблона (используется для `[give_item] @template:` и `/em giveitem`).
#[must_use]
pub fn build_button_item_spec(
    btn: &CompiledButton,
    snap: &PlaceholderSnapshot,
    locale: &str,
    default_locale: &str,
    override_amount: Option<u8>,
) -> GuiItemSpec {
    let mut spec = build_gui_item_spec(btn, None, snap, locale, default_locale);
    if let Some(amt) = override_amount {
        spec.count = amt.clamp(1, 99);
    }
    spec
}

fn build_gui_item_spec(
    btn: &CompiledButton,
    frame: Option<&CompiledButtonFrame>,
    snap: &PlaceholderSnapshot,
    locale: &str,
    default_locale: &str,
) -> GuiItemSpec {
    let raw_mat = frame
        .and_then(|f| f.material.as_deref())
        .unwrap_or(&btn.material);
    let mat = normalize_item_key(&snap.apply(raw_mat));
    let amount = frame.and_then(|f| f.amount).unwrap_or(btn.amount);
    let glint = frame.and_then(|f| f.glint).unwrap_or(btn.glint);
    let hide_tooltip = frame
        .and_then(|f| f.hide_tooltip)
        .unwrap_or(btn.hide_tooltip);
    let hide_attributes = frame
        .and_then(|f| f.hide_attributes)
        .unwrap_or(btn.hide_attributes);
    let unbreakable = frame.and_then(|f| f.unbreakable).unwrap_or(btn.unbreakable);

    let mut spec = GuiItemSpec::new(mat, amount)
        .glint(glint)
        .hide_tooltip(hide_tooltip)
        .hide_attributes(hide_attributes)
        .unbreakable(unbreakable);

    if let Some(italic) = frame.and_then(|f| f.italic).or(btn.italic) {
        spec = spec.italic(italic);
    }

    let name_opt = frame.and_then(|f| f.name.as_ref()).or(btn.name.as_ref());
    if let Some(name) = name_opt {
        let resolved = name.resolve(locale, default_locale);
        spec = spec.name(snap.apply(resolved));
    }

    let lore_opt = frame.and_then(|f| f.lore.as_ref()).or(btn.lore.as_ref());
    if let Some(lore) = lore_opt {
        let lines = lore.resolve(locale, default_locale);
        if !lines.is_empty() {
            spec = spec.lore(snap.apply_vec(lines));
        }
    }

    if let Some(cmd) = frame
        .and_then(|f| f.custom_model_data)
        .or(btn.custom_model_data)
    {
        spec = spec.custom_model_data(cmd);
    }
    if let Some(model) = frame
        .and_then(|f| f.item_model.as_deref())
        .or(btn.item_model.as_deref())
    {
        spec = spec.item_model(snap.apply(model));
    }
    if let Some(tex) = frame
        .and_then(|f| f.skull_texture.as_deref())
        .or(btn.skull_texture.as_deref())
    {
        spec = spec.skull_texture(snap.apply(tex));
    }
    if let Some(owner) = frame
        .and_then(|f| f.skull_owner.as_deref())
        .or(btn.skull_owner.as_deref())
    {
        spec = spec.skull_owner(snap.apply(owner));
    }
    if let Some(hex) = frame
        .and_then(|f| f.dyed_color.as_deref())
        .or(btn.dyed_color.as_deref())
    {
        spec = spec.dyed_color_hex(&snap.apply(hex));
    }

    let enchants = frame
        .and_then(|f| f.enchantments.as_deref())
        .unwrap_or(&btn.enchantments);
    for (ench_id, level) in enchants {
        spec = spec.enchantment(ench_id.clone(), *level);
    }
    spec
}

fn append_preview_lore(
    mut spec: GuiItemSpec,
    slot: u32,
    btn: &CompiledButton,
    layer_count: usize,
) -> GuiItemSpec {
    spec = spec.hide_tooltip(false);
    spec = spec
        .add_lore("&8────────────────────")
        .add_lore(format!(
            "&d[Preview] &f{} &8| &7Slot: &e{} &8| &7P: &e{}",
            btn.id, slot, btn.priority
        ));
    if layer_count > 1 {
        spec = spec.add_lore(format!(
            "&7Layers on slot: &f{layer_count} &8(click to inspect)"
        ));
    }
    if btn.frames.len() > 1 {
        spec = spec.add_lore(format!(
            "&7Animation: &b{} frames &8({}t)",
            btn.frames.len(),
            btn.frame_interval_ticks
        ));
    }
    if let Some(cd) = btn.cooldown {
        spec = spec.add_lore(format!("&7Cooldown: &6{}", format_duration_compact(cd)));
    }
    spec
}
