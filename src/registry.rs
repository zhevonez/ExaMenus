use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use exa_core::config::{load_json_dir, parse_jsonc};
use exa_core::fs_safe::{PluginFs, SafeRead};
use exa_core::placeholders::extract_placeholders;

use crate::actions::{ParsedAction, TEMPLATE_ITEM_PREFIX, parse_action};
use crate::conditions::{collect_block_placeholders, validate_requirement};
use crate::config::{EconomyIntegrationConfig, ExaMenusConfig};
use crate::eco_ipc::parse_money_amount;
use crate::schema::{
    BedrockMenuConfig, ButtonDef, ButtonFrameDef, JavaDialogConfig, LocalizedLore, LocalizedString,
    MenuArgSpec, MenuDialogType, MenuFileDef, MenuRenderMode, MenuScreenSize, PaginationSource,
    RequirementBlock, TemplatesFile, is_valid_url_or_placeholder,
};

const DEFAULT_FRAME_INTERVAL_TICKS: u64 = 10;

/// Уровень серьёзности диагностического сообщения `/em validate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueSeverity {
    Error,
    Warning,
}

/// Одна проблема, найденная при загрузке или проверке конфигов меню.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub severity: IssueSeverity,
    pub source: String,
    pub message: String,
}

/// Полный отчёт валидации каталога меню и шаблонов.
#[derive(Debug, Clone, Default)]
pub struct ValidationReport {
    pub menus_loaded: usize,
    pub templates_loaded: usize,
    pub issues: Vec<ValidationIssue>,
}

impl ValidationReport {
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == IssueSeverity::Error)
            .count()
    }

    #[must_use]
    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == IssueSeverity::Warning)
            .count()
    }

    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }

    fn error(&mut self, source: impl Into<String>, message: impl Into<String>) {
        self.issues.push(ValidationIssue {
            severity: IssueSeverity::Error,
            source: source.into(),
            message: message.into(),
        });
    }

    fn warn(&mut self, source: impl Into<String>, message: impl Into<String>) {
        self.issues.push(ValidationIssue {
            severity: IssueSeverity::Warning,
            source: source.into(),
            message: message.into(),
        });
    }
}

/// Скомпилированное описание аргумента меню `/menu <id> [args...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledMenuArg {
    pub name: String,
    pub required: bool,
    pub default: Option<String>,
}

/// Скомпилированный кадр анимации кнопки.
#[derive(Debug, Clone)]
pub struct CompiledButtonFrame {
    pub material: Option<String>,
    pub amount: Option<u8>,
    pub name: Option<LocalizedString>,
    pub lore: Option<LocalizedLore>,
    pub glint: Option<bool>,
    pub italic: Option<bool>,
    pub custom_model_data: Option<i32>,
    pub item_model: Option<String>,
    pub skull_texture: Option<String>,
    pub skull_owner: Option<String>,
    pub dyed_color: Option<String>,
    pub hide_tooltip: Option<bool>,
    pub hide_attributes: Option<bool>,
    pub unbreakable: Option<bool>,
    pub enchantments: Option<Vec<(String, i32)>>,
}

/// Скомпилированная кнопка после наследования от шаблона.
#[derive(Debug, Clone)]
pub struct CompiledButton {
    pub id: String,
    pub priority: i32,
    pub material: String,
    pub amount: u8,
    pub name: Option<LocalizedString>,
    pub lore: Option<LocalizedLore>,
    pub glint: bool,
    pub italic: Option<bool>,
    pub custom_model_data: Option<i32>,
    pub item_model: Option<String>,
    pub skull_texture: Option<String>,
    pub skull_owner: Option<String>,
    pub dyed_color: Option<String>,
    pub hide_tooltip: bool,
    pub hide_attributes: bool,
    pub unbreakable: bool,
    pub enchantments: Vec<(String, i32)>,
    pub bedrock_image: Option<String>,
    pub bedrock_hidden: bool,
    pub dialog_url: Option<String>,
    pub dialog_width: Option<u32>,
    pub dialog_hidden: bool,
    pub frames: Vec<CompiledButtonFrame>,
    pub frame_interval_ticks: u64,
    pub cooldown: Option<Duration>,
    pub cooldown_group: Option<String>,
    pub cooldown_bypass_permission: Option<String>,
    pub cooldown_message: Option<LocalizedString>,
    pub cooldown_actions: Vec<String>,
    pub view_requirement: Option<RequirementBlock>,
    pub click_requirement: Option<RequirementBlock>,
    pub left_click_requirement: Option<RequirementBlock>,
    pub right_click_requirement: Option<RequirementBlock>,
    pub shift_left_click_requirement: Option<RequirementBlock>,
    pub shift_right_click_requirement: Option<RequirementBlock>,
    pub middle_click_requirement: Option<RequirementBlock>,
    pub click_actions: Vec<String>,
    pub left_click_actions: Option<Vec<String>>,
    pub right_click_actions: Option<Vec<String>>,
    pub shift_left_click_actions: Option<Vec<String>>,
    pub shift_right_click_actions: Option<Vec<String>>,
    pub middle_click_actions: Option<Vec<String>>,
}

impl CompiledButton {
    /// Возвращает ключ кулдауна (группу `cooldown_group` либо `"{menu_id}:{button_id}"`).
    #[must_use]
    pub fn cooldown_key(&self, menu_id: &str) -> String {
        if let Some(ref group) = self.cooldown_group {
            group.clone()
        } else {
            format!("{menu_id}:{}", self.id)
        }
    }

    #[must_use]
    pub fn has_cooldown_tracking(&self) -> bool {
        self.cooldown.is_some() || self.cooldown_group.is_some()
    }

    /// Проверяет, есть ли у кнопки хотя бы одно интерактивное действие или URL.
    #[must_use]
    pub fn has_any_action(&self) -> bool {
        !self.click_actions.is_empty()
            || self.left_click_actions.as_ref().is_some_and(|v| !v.is_empty())
            || self.right_click_actions.as_ref().is_some_and(|v| !v.is_empty())
            || self
                .shift_left_click_actions
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || self
                .shift_right_click_actions
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || self
                .middle_click_actions
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || self.dialog_url.is_some()
    }

    /// Считается ли кнопка чисто декоративной (например, стеклянная рамка без текста и действий).
    #[must_use]
    pub fn is_decorative(&self) -> bool {
        if self.hide_tooltip && !self.has_any_action() {
            return true;
        }
        let blank_name = self.name.as_ref().is_none_or(LocalizedString::is_empty);
        let blank_lore = self
            .lore
            .as_ref()
            .is_none_or(|l| l.all_lines().iter().all(|s| s.trim().is_empty()));
        blank_name && blank_lore && !self.has_any_action()
    }
}

/// Скомпилированная секция автоматической пагинации меню.
#[derive(Debug, Clone)]
pub struct CompiledPagination {
    pub content_slots: Vec<u32>,
    pub source: PaginationSource,
    pub items: Vec<BTreeMap<String, String>>,
    pub item_template: Arc<CompiledButton>,
    pub empty_slot: Option<Arc<CompiledButton>>,
}

/// Скомпилированное меню, готовое к мгновенному рендеру и батч-запросу плейсхолдеров.
#[derive(Debug, Clone)]
pub struct CompiledMenu {
    pub id: String,
    pub source_path: String,
    pub title: LocalizedString,
    pub size: MenuScreenSize,
    pub render_mode: MenuRenderMode,
    pub bedrock: BedrockMenuConfig,
    pub dialog: JavaDialogConfig,
    pub open_commands: Vec<String>,
    pub open_permission: Option<String>,
    pub open_item: Option<Arc<CompiledButton>>,
    pub click_cooldown_ms: Option<u64>,
    pub update_interval_ticks: Option<u64>,
    /// Итоговый шаг тикера GUI (НОД `update_interval_ticks` и всех `frame_interval_ticks` анимированных кнопок).
    pub tick_interval_ticks: Option<u64>,
    pub args: Vec<CompiledMenuArg>,
    pub args_usage: Option<LocalizedString>,
    pub open_requirement: Option<RequirementBlock>,
    pub open_actions: Vec<String>,
    pub close_actions: Vec<String>,
    pub pagination: Option<CompiledPagination>,
    /// Кнопки по слотам, отсортированные по `(priority, id)` (меньший `priority` проверяется первым).
    pub slot_layers: BTreeMap<u32, Vec<Arc<CompiledButton>>>,
    /// Слоты, в которых есть кнопки с покадровой анимацией (`frames.len() > 1`).
    pub animated_slots: Vec<u32>,
    /// Слоты, в которых есть кнопки с отслеживанием кулдауна (для динамического `%cooldown_remaining%`).
    pub cooldown_slots: Vec<u32>,
    /// Все уникальные `%placeholder%`, встречающиеся в заголовке, кнопках, кадрах, условиях и действиях.
    pub referenced_placeholders: Vec<String>,
}

impl CompiledMenu {
    /// Формирует подсказку синтаксиса аргументов (например, `/menu pay <target> [amount]`).
    #[must_use]
    pub fn default_usage_hint(&self) -> String {
        let mut out = format!("/menu {}", self.id);
        for arg in &self.args {
            if arg.required && arg.default.is_none() {
                out.push_str(&format!(" <{}>", arg.name));
            } else {
                out.push_str(&format!(" [{}]", arg.name));
            }
        }
        out
    }
}

#[derive(Default)]
struct CompiledCatalog {
    menus: BTreeMap<String, Arc<CompiledMenu>>,
    open_command_map: HashMap<String, String>,
    raw_templates: BTreeMap<String, ButtonDef>,
    compiled_templates: HashMap<String, Arc<CompiledButton>>,
}

/// Потокобезопасный реестр скомпилированных меню, шаблонов и команд открытия.
#[derive(Default)]
pub struct MenuRegistry {
    catalog: RwLock<CompiledCatalog>,
}

impl MenuRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Загружает (или перезагружает) шаблоны и все файлы меню из файловой системы плагина.
    pub fn reload(&self, fs: &PluginFs, cfg: &ExaMenusConfig) -> ValidationReport {
        let (templates, mut report) = load_templates(fs, &cfg.general.templates_file);

        // Валидация глобальных Server Links из config.json
        for (idx, link) in cfg.server_links.links.iter().enumerate() {
            let src = format!("config.json#server_links[{idx}]");
            if !is_valid_url_or_placeholder(&link.url) {
                report.error(&src, format!("invalid server link URL '{}'", link.url));
            }
            if link.known.is_none()
                && link
                    .label
                    .as_ref()
                    .is_none_or(LocalizedString::is_empty)
            {
                report.error(
                    &src,
                    "server link must specify either 'known' or non-empty 'label'",
                );
            }
        }

        let dir_report = match load_json_dir::<MenuFileDef>(fs, &cfg.general.menus_dir) {
            Ok(rep) => rep,
            Err(err) => {
                report.error(
                    &cfg.general.menus_dir,
                    format!("failed to scan menus directory: {err}"),
                );
                let mut guard = self.catalog.write().unwrap_or_else(PoisonError::into_inner);
                *guard = CompiledCatalog::default();
                return report;
            }
        };

        for file_err in dir_report.errors {
            report.error(
                file_err.relative_path,
                format!("parse error: {}", file_err.message),
            );
        }

        let compiled = compile_catalog(&templates, dir_report.loaded, &cfg.economy, &mut report);

        let mut guard = self.catalog.write().unwrap_or_else(PoisonError::into_inner);
        *guard = compiled;
        report
    }

    #[must_use]
    pub fn get_menu(&self, id: &str) -> Option<Arc<CompiledMenu>> {
        let key = id.trim().to_ascii_lowercase();
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        guard.menus.get(&key).cloned()
    }

    #[must_use]
    pub fn resolve_open_command(&self, cmd_name: &str) -> Option<String> {
        let key = cmd_name.trim().trim_start_matches('/').to_ascii_lowercase();
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        guard.open_command_map.get(&key).cloned()
    }

    #[must_use]
    pub fn list_menus(&self) -> Vec<Arc<CompiledMenu>> {
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        guard.menus.values().cloned().collect()
    }

    #[must_use]
    pub fn list_menu_ids(&self) -> Vec<String> {
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        guard.menus.keys().cloned().collect()
    }

    #[must_use]
    pub fn list_open_commands(&self) -> Vec<String> {
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        let mut cmds: Vec<String> = guard.open_command_map.keys().cloned().collect();
        cmds.sort();
        cmds
    }

    /// Возвращает скомпилированный шаблон для `[give_item] @template:<name>`.
    #[must_use]
    pub fn get_compiled_template(&self, name: &str) -> Option<Arc<CompiledButton>> {
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        guard.compiled_templates.get(name).cloned()
    }

    /// Разворачивает наследование шаблона для визуального предпросмотра в `/em edit`.
    #[must_use]
    pub fn resolve_button_for_preview(&self, raw: &ButtonDef) -> ButtonDef {
        let guard = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        let mut dummy_report = ValidationReport::default();
        resolve_template_inheritance("editor", raw, &guard.raw_templates, &mut dummy_report)
    }
}

fn load_templates(fs: &PluginFs, rel_path: &str) -> (BTreeMap<String, ButtonDef>, ValidationReport) {
    let mut report = ValidationReport::default();

    let raw = match fs.read_string(rel_path) {
        Ok(SafeRead::Found(text)) => text,
        Ok(SafeRead::NotFound) => return (BTreeMap::new(), report),
        Ok(SafeRead::PermissionDenied) => {
            report.error(rel_path, "permission denied while reading templates file");
            return (BTreeMap::new(), report);
        }
        Err(err) => {
            report.error(rel_path, format!("failed to read templates: {err}"));
            return (BTreeMap::new(), report);
        }
    };

    match parse_jsonc::<TemplatesFile>(&raw) {
        Ok(parsed) => {
            report.templates_loaded = parsed.templates.len();
            (parsed.templates, report)
        }
        Err(err) => {
            report.error(rel_path, format!("invalid JSONC in templates file: {err}"));
            (BTreeMap::new(), report)
        }
    }
}

fn compile_catalog(
    templates: &BTreeMap<String, ButtonDef>,
    loaded: Vec<exa_core::config::LoadedConfigFile<MenuFileDef>>,
    eco_cfg: &EconomyIntegrationConfig,
    report: &mut ValidationReport,
) -> CompiledCatalog {
    let mut catalog = CompiledCatalog {
        raw_templates: templates.clone(),
        ..Default::default()
    };
    let mut pending_open_menu_refs: Vec<(String, String)> = Vec::new();
    let mut pending_template_item_refs: Vec<(String, String)> = Vec::new();

    for (tpl_name, tpl_def) in templates {
        let src = format!("template:{tpl_name}");
        validate_button_def_actions_and_reqs(
            &src,
            tpl_def,
            eco_cfg,
            report,
            &mut pending_open_menu_refs,
            &mut pending_template_item_refs,
        );
        let merged = resolve_template_inheritance(&src, tpl_def, templates, report);
        if let Some(ref mat) = merged.material
            && !mat.trim().is_empty()
        {
            let compiled = build_compiled_button(&src, tpl_name, merged.clone(), mat.clone(), None, report);
            catalog
                .compiled_templates
                .insert(tpl_name.clone(), Arc::new(compiled));
        }
    }

    for entry in loaded {
        let menu_id = entry
            .value
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&entry.id)
            .to_ascii_lowercase();

        if catalog.menus.contains_key(&menu_id) {
            report.error(
                &entry.relative_path,
                format!("duplicate menu id '{menu_id}' (already loaded from another file)"),
            );
            continue;
        }

        let menu = compile_single_menu(
            &menu_id,
            &entry.relative_path,
            entry.value,
            templates,
            eco_cfg,
            report,
            &mut pending_open_menu_refs,
            &mut pending_template_item_refs,
        );

        for cmd in &menu.open_commands {
            let norm = cmd.trim().trim_start_matches('/').to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            if matches!(norm.as_str(), "menu" | "examenus" | "em") {
                report.warn(
                    &entry.relative_path,
                    format!("open_command '/{norm}' conflicts with built-in ExaMenus command"),
                );
                continue;
            }
            if let Some(prev_menu) = catalog.open_command_map.get(&norm) {
                report.error(
                    &entry.relative_path,
                    format!(
                        "duplicate open_command '/{norm}' (already bound to menu '{prev_menu}')"
                    ),
                );
            } else {
                catalog.open_command_map.insert(norm, menu_id.clone());
            }
        }

        catalog.menus.insert(menu_id, Arc::new(menu));
    }

    for (source, target) in pending_open_menu_refs {
        if target.contains('%') {
            continue;
        }
        let key = target.trim().to_ascii_lowercase();
        if !catalog.menus.contains_key(&key) {
            report.error(
                source,
                format!("[open_menu] references unknown menu '{target}'"),
            );
        }
    }

    for (source, tpl_name) in pending_template_item_refs {
        if tpl_name.contains('%') {
            continue;
        }
        let key = tpl_name.trim();
        if !catalog.compiled_templates.contains_key(key) {
            report.error(
                source,
                format!("@template:{key} references unknown or material-less template"),
            );
        }
    }

    report.menus_loaded = catalog.menus.len();
    catalog
}

#[allow(clippy::too_many_arguments)]
fn compile_single_menu(
    menu_id: &str,
    source_file: &str,
    def: MenuFileDef,
    templates: &BTreeMap<String, ButtonDef>,
    eco_cfg: &EconomyIntegrationConfig,
    report: &mut ValidationReport,
    pending_open_menu_refs: &mut Vec<(String, String)>,
    pending_template_item_refs: &mut Vec<(String, String)>,
) -> CompiledMenu {
    let size = resolve_menu_size(source_file, &def, report);
    let slot_count = size.slot_count();
    let (grid_w, grid_h) = size.grid_dims();

    if def.title.is_empty() {
        report.warn(source_file, "menu 'title' is empty");
    }

    let update_interval_ticks = match def.update_interval_ticks {
        Some(0) | None => None,
        Some(1) => {
            report.warn(
                source_file,
                "update_interval_ticks = 1 runs every tick; consider >= 5 ticks",
            );
            Some(1)
        }
        Some(v) => Some(v),
    };

    let compiled_args = compile_menu_args(source_file, &def.args, report);
    let bedrock_cfg = def.bedrock.unwrap_or_default();
    let dialog_cfg = def.dialog.unwrap_or_default();

    for (idx, link) in dialog_cfg.links.iter().enumerate() {
        let src = format!("{source_file}#dialog.links[{idx}]");
        if !is_valid_url_or_placeholder(&link.url) {
            report.error(&src, format!("invalid dialog link URL '{}'", link.url));
        }
        if link.known.is_none()
            && link
                .label
                .as_ref()
                .is_none_or(LocalizedString::is_empty)
        {
            report.error(
                &src,
                "dialog link must specify either 'known' or non-empty 'label'",
            );
        }
    }

    let mut layout_slots: HashMap<char, Vec<u32>> = HashMap::new();
    if !def.layout.is_empty() {
        if def.layout.len() > grid_h {
            report.error(
                source_file,
                format!(
                    "layout has {} row(s), exceeding container height {} ({})",
                    def.layout.len(),
                    grid_h,
                    size.label()
                ),
            );
        }
        for (row_idx, row_str) in def.layout.iter().enumerate() {
            let chars: Vec<char> = row_str.chars().collect();
            if chars.len() != grid_w {
                report.warn(
                    source_file,
                    format!(
                        "layout row {} has {} char(s), expected {} for {}",
                        row_idx + 1,
                        chars.len(),
                        grid_w,
                        size.label()
                    ),
                );
            }
            if row_idx >= grid_h {
                continue;
            }
            for (col_idx, ch) in chars.into_iter().enumerate() {
                if col_idx >= grid_w || ch == '.' || ch == ' ' {
                    continue;
                }
                let slot = (row_idx * grid_w + col_idx) as u32;
                if slot < slot_count {
                    layout_slots.entry(ch).or_default().push(slot);
                }
            }
        }
    }

    if let Some(ref open_req) = def.open_requirement {
        validate_req_block(
            &format!("{source_file}#open_requirement"),
            open_req,
            eco_cfg,
            report,
            pending_open_menu_refs,
            pending_template_item_refs,
        );
    }
    validate_action_list(
        &format!("{source_file}#open_actions"),
        &def.open_actions,
        eco_cfg,
        report,
        pending_open_menu_refs,
        pending_template_item_refs,
    );
    validate_action_list(
        &format!("{source_file}#close_actions"),
        &def.close_actions,
        eco_cfg,
        report,
        pending_open_menu_refs,
        pending_template_item_refs,
    );

    let mut slot_layers: BTreeMap<u32, Vec<Arc<CompiledButton>>> = BTreeMap::new();
    let mut non_hidden_dialog_buttons: usize = 0;
    let mut placeholders: Vec<String> = Vec::new();
    for text in def.title.all_texts() {
        placeholders.extend(extract_placeholders(text));
    }
    if let Some(ref usage) = def.args_usage {
        for text in usage.all_texts() {
            placeholders.extend(extract_placeholders(text));
        }
    }
    if let Some(ref content) = bedrock_cfg.content {
        for text in content.all_texts() {
            placeholders.extend(extract_placeholders(text));
        }
    }
    for body_line in &dialog_cfg.body {
        for text in body_line.all_texts() {
            placeholders.extend(extract_placeholders(text));
        }
    }
    if let Some(ref ext_title) = dialog_cfg.external_title {
        for text in ext_title.all_texts() {
            placeholders.extend(extract_placeholders(text));
        }
    }
    for link in &dialog_cfg.links {
        placeholders.extend(extract_placeholders(&link.url));
        if let Some(ref perm) = link.permission {
            placeholders.extend(extract_placeholders(perm));
        }
        if let Some(ref lbl) = link.label {
            for text in lbl.all_texts() {
                placeholders.extend(extract_placeholders(text));
            }
        }
    }
    if let Some(ref open_req) = def.open_requirement {
        collect_block_placeholders(open_req, &mut placeholders);
    }
    for act in &def.open_actions {
        placeholders.extend(extract_placeholders(act));
    }
    for act in &def.close_actions {
        placeholders.extend(extract_placeholders(act));
    }

    let mut tick_candidates: Vec<u64> = Vec::new();
    if let Some(iv) = update_interval_ticks {
        tick_candidates.push(iv);
    }

    // Компиляция опционального предмета-открывателя (open_item для /em giveitem)
    let open_item = def.open_item.and_then(|raw_item| {
        let item_src = format!("{source_file}#open_item");
        let merged = resolve_template_inheritance(&item_src, &raw_item, templates, report);
        let material = merged.material.clone().unwrap_or_default();
        if material.trim().is_empty() {
            report.error(&item_src, "open_item is missing 'material'");
            None
        } else {
            Some(Arc::new(build_compiled_button(
                &item_src,
                "open_item",
                merged,
                material,
                update_interval_ticks,
                report,
            )))
        }
    });

    // Компиляция опциональной пагинации
    let pagination = def.pagination.and_then(|pag| {
        let pag_src = format!("{source_file}#pagination");
        let mut slots_unique = Vec::new();
        let mut seen = BTreeSet::new();
        for spec in &pag.content_slots {
            match spec.expand() {
                Ok(expanded) => {
                    for s in expanded {
                        if s < slot_count {
                            if seen.insert(s) {
                                slots_unique.push(s);
                            }
                        } else {
                            report.error(
                                &pag_src,
                                format!("pagination slot {s} is out of bounds (max {})", slot_count - 1),
                            );
                        }
                    }
                }
                Err(err) => {
                    report.error(&pag_src, format!("invalid pagination content_slots: {err}"));
                }
            }
        }
        if slots_unique.is_empty() {
            report.error(&pag_src, "pagination.content_slots cannot be empty");
            return None;
        }

        let tpl_src = format!("{pag_src}.item_template");
        let merged_tpl =
            resolve_template_inheritance(&tpl_src, &pag.item_template, templates, report);
        validate_button_def_actions_and_reqs(
            &tpl_src,
            &merged_tpl,
            eco_cfg,
            report,
            pending_open_menu_refs,
            pending_template_item_refs,
        );
        let tpl_mat = merged_tpl.material.clone().unwrap_or_default();
        if tpl_mat.trim().is_empty() {
            report.error(&tpl_src, "pagination.item_template is missing 'material'");
            return None;
        }
        let compiled_tpl = Arc::new(build_compiled_button(
            &tpl_src,
            "__page_item__",
            merged_tpl,
            tpl_mat,
            update_interval_ticks,
            report,
        ));
        collect_button_placeholders(&compiled_tpl, &mut placeholders);
        if compiled_tpl.frames.len() > 1 {
            tick_candidates.push(compiled_tpl.frame_interval_ticks);
        }

        let empty_slot = pag.empty_slot.and_then(|raw_empty| {
            let empty_src = format!("{pag_src}.empty_slot");
            let merged_empty =
                resolve_template_inheritance(&empty_src, &raw_empty, templates, report);
            let mat = merged_empty.material.clone().unwrap_or_default();
            if mat.trim().is_empty() {
                report.error(&empty_src, "pagination.empty_slot is missing 'material'");
                None
            } else {
                let compiled_empty = Arc::new(build_compiled_button(
                    &empty_src,
                    "__page_empty__",
                    merged_empty,
                    mat,
                    update_interval_ticks,
                    report,
                ));
                collect_button_placeholders(&compiled_empty, &mut placeholders);
                Some(compiled_empty)
            }
        });

        Some(CompiledPagination {
            content_slots: slots_unique,
            source: pag.source,
            items: pag.items,
            item_template: compiled_tpl,
            empty_slot,
        })
    });

    for (btn_key, raw_btn) in def.items {
        let btn_src = format!("{source_file}#{btn_key}");
        let merged = resolve_template_inheritance(&btn_src, &raw_btn, templates, report);

        validate_button_def_actions_and_reqs(
            &btn_src,
            &merged,
            eco_cfg,
            report,
            pending_open_menu_refs,
            pending_template_item_refs,
        );

        let material = merged.material.clone().unwrap_or_default();
        if material.trim().is_empty() {
            report.error(&btn_src, "button is missing 'material'");
            continue;
        }

        let target_slots =
            resolve_button_slots(&btn_src, &btn_key, &merged, &layout_slots, slot_count, report);
        if target_slots.is_empty() {
            report.warn(
                &btn_src,
                "button is not placed in any slot (no slot/slots/layout match)",
            );
            continue;
        }

        let compiled = Arc::new(build_compiled_button(
            &btn_src,
            &btn_key,
            merged,
            material,
            update_interval_ticks,
            report,
        ));
        if compiled.frames.len() > 1 {
            tick_candidates.push(compiled.frame_interval_ticks);
        }
        collect_button_placeholders(&compiled, &mut placeholders);

        for slot in target_slots {
            slot_layers
                .entry(slot)
                .or_default()
                .push(Arc::clone(&compiled));
        }
        if !compiled.dialog_hidden && !(dialog_cfg.hide_decorative && compiled.is_decorative()) {
            non_hidden_dialog_buttons += 1;
        }
    }

    let mut animated_slots = Vec::new();
    let mut cooldown_slots = Vec::new();

    for (&slot, layers) in &mut slot_layers {
        layers.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        if layers.iter().any(|b| b.frames.len() > 1) {
            animated_slots.push(slot);
        }
        if layers.iter().any(|b| b.has_cooldown_tracking()) {
            cooldown_slots.push(slot);
        }
    }

    // Проверка инвариантов Java 1.21.6+ Dialogs при статической валидации
    if def.render_mode == MenuRenderMode::JavaDialog {
        let dialog_type = dialog_cfg.dialog_type.unwrap_or_default();
        let non_hidden_count = non_hidden_dialog_buttons;
        match dialog_type {
            MenuDialogType::Confirmation if non_hidden_count != 2 => {
                report.warn(
                    source_file,
                    format!(
                        "dialog_type 'confirmation' expects 2 visible buttons (yes/no), found {non_hidden_count}; will safely fall back to multi_action at runtime"
                    ),
                );
            }
            MenuDialogType::Notice if non_hidden_count > 1 => {
                report.warn(
                    source_file,
                    format!(
                        "dialog_type 'notice' supports at most 1 button, found {non_hidden_count}; will fall back to multi_action at runtime"
                    ),
                );
            }
            _ => {}
        }
        if let Some(w) = dialog_cfg.button_width
            && (w == 0 || w > 1024)
        {
            report.warn(
                source_file,
                format!("dialog.button_width {w} is outside Minecraft 1..=1024 range; will be clamped"),
            );
        }
    }

    let tick_interval_ticks = compute_tick_interval(&tick_candidates);

    let unique_placeholders: Vec<String> = placeholders
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let open_commands = def
        .open_command
        .into_vec()
        .into_iter()
        .map(|c| c.trim_start_matches('/').to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();

    CompiledMenu {
        id: menu_id.to_owned(),
        source_path: source_file.to_owned(),
        title: def.title,
        size,
        render_mode: def.render_mode,
        bedrock: bedrock_cfg,
        dialog: dialog_cfg,
        open_commands,
        open_permission: def
            .open_permission
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty()),
        open_item,
        click_cooldown_ms: def.click_cooldown_ms,
        update_interval_ticks,
        tick_interval_ticks,
        args: compiled_args,
        args_usage: def.args_usage,
        open_requirement: def.open_requirement,
        open_actions: def.open_actions,
        close_actions: def.close_actions,
        pagination,
        slot_layers,
        animated_slots,
        cooldown_slots,
        referenced_placeholders: unique_placeholders,
    }
}

fn compile_menu_args(
    source_file: &str,
    specs: &[MenuArgSpec],
    report: &mut ValidationReport,
) -> Vec<CompiledMenuArg> {
    let mut out = Vec::with_capacity(specs.len());
    let mut seen = BTreeSet::new();
    let mut seen_optional = false;

    for spec in specs {
        let (raw_name, required, default) = match spec {
            MenuArgSpec::Short(s) => {
                let trimmed = s.trim();
                if let Some(opt_name) = trimmed.strip_suffix('?') {
                    (opt_name.trim(), false, None)
                } else {
                    (trimmed, true, None)
                }
            }
            MenuArgSpec::Detailed(d) => (
                d.name.trim(),
                d.required && d.default.is_none(),
                d.default.clone(),
            ),
        };

        if raw_name.is_empty()
            || !raw_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            report.error(
                source_file,
                format!("invalid menu arg name '{raw_name}' (use ASCII letters, digits or '_')"),
            );
            continue;
        }

        let norm = raw_name.to_ascii_lowercase();
        if !seen.insert(norm.clone()) {
            report.error(source_file, format!("duplicate menu arg '{norm}'"));
            continue;
        }

        if required && seen_optional {
            report.warn(
                source_file,
                format!("required menu arg '{norm}' declared after an optional arg"),
            );
        }
        if !required {
            seen_optional = true;
        }

        out.push(CompiledMenuArg {
            name: norm,
            required,
            default,
        });
    }

    out
}

fn compute_tick_interval(intervals: &[u64]) -> Option<u64> {
    let mut acc: Option<u64> = None;
    for &iv in intervals {
        if iv == 0 {
            continue;
        }
        acc = Some(match acc {
            Some(cur) => gcd_u64(cur, iv),
            None => iv,
        });
    }
    acc.map(|v| v.max(1))
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn resolve_menu_size(
    source_file: &str,
    def: &MenuFileDef,
    report: &mut ValidationReport,
) -> MenuScreenSize {
    if let Some(size) = def.size {
        return size;
    }
    if !def.layout.is_empty() {
        if let Some(inferred) = MenuScreenSize::from_rows(def.layout.len()) {
            return inferred;
        }
        report.error(
            source_file,
            format!(
                "cannot infer container size from layout with {} rows (expected 1..=6)",
                def.layout.len()
            ),
        );
    }
    MenuScreenSize::Generic9x3
}

fn resolve_template_inheritance(
    btn_src: &str,
    raw: &ButtonDef,
    templates: &BTreeMap<String, ButtonDef>,
    report: &mut ValidationReport,
) -> ButtonDef {
    let mut chain: Vec<&ButtonDef> = vec![raw];
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut current_tpl = raw.template.as_deref();

    while let Some(tpl_name) = current_tpl {
        let key = tpl_name.trim();
        if !visited.insert(key) {
            report.error(
                btn_src,
                format!("cyclic template inheritance detected at '{key}'"),
            );
            break;
        }
        match templates.get(key) {
            Some(tpl) => {
                chain.push(tpl);
                current_tpl = tpl.template.as_deref();
            }
            None => {
                report.error(btn_src, format!("unknown template '{key}'"));
                break;
            }
        }
    }

    let mut acc = ButtonDef::default();
    for layer in chain.into_iter().rev() {
        acc = layer.merge_over(&acc);
    }
    acc
}

fn resolve_button_slots(
    btn_src: &str,
    btn_key: &str,
    btn: &ButtonDef,
    layout_slots: &HashMap<char, Vec<u32>>,
    slot_count: u32,
    report: &mut ValidationReport,
) -> Vec<u32> {
    let mut unique = BTreeSet::new();

    if let Some(single) = btn.slot {
        if single < slot_count {
            unique.insert(single);
        } else {
            report.error(
                btn_src,
                format!("slot {single} is out of bounds (max {})", slot_count - 1),
            );
        }
    }

    for spec in &btn.slots {
        match spec.expand() {
            Ok(expanded) => {
                for s in expanded {
                    if s < slot_count {
                        unique.insert(s);
                    } else {
                        report.error(
                            btn_src,
                            format!("slot {s} is out of bounds (max {})", slot_count - 1),
                        );
                    }
                }
            }
            Err(err) => {
                report.error(btn_src, format!("invalid slots entry: {err}"));
            }
        }
    }

    if let Some(ref lc) = btn.layout_char {
        let chars: Vec<char> = lc.chars().collect();
        if chars.len() != 1 {
            report.error(
                btn_src,
                format!("'layout_char' must be a single character, got '{lc}'"),
            );
        } else if let Some(slots) = layout_slots.get(&chars[0]) {
            unique.extend(slots.iter().copied());
        } else {
            report.warn(
                btn_src,
                format!("layout_char '{}' does not appear in menu layout", chars[0]),
            );
        }
    } else if btn.slot.is_none() && btn.slots.is_empty() {
        let key_chars: Vec<char> = btn_key.chars().collect();
        if key_chars.len() == 1
            && let Some(slots) = layout_slots.get(&key_chars[0])
        {
            unique.extend(slots.iter().copied());
        }
    }

    unique.into_iter().collect()
}

fn build_compiled_button(
    btn_src: &str,
    id: &str,
    def: ButtonDef,
    material: String,
    menu_update_interval: Option<u64>,
    report: &mut ValidationReport,
) -> CompiledButton {
    let enchantments = def
        .enchantments
        .map(|m| m.into_iter().collect())
        .unwrap_or_default();

    let frames: Vec<CompiledButtonFrame> = def
        .frames
        .unwrap_or_default()
        .into_iter()
        .map(compile_frame)
        .collect();

    let frame_interval_ticks = match def.frame_interval_ticks {
        Some(0) => {
            report.warn(btn_src, "frame_interval_ticks cannot be 0; using default");
            menu_update_interval.unwrap_or(DEFAULT_FRAME_INTERVAL_TICKS)
        }
        Some(v) => v,
        None => menu_update_interval.unwrap_or(DEFAULT_FRAME_INTERVAL_TICKS),
    };

    let cooldown = def
        .cooldown
        .as_ref()
        .and_then(|spec| spec.to_duration().ok())
        .filter(|dur| !dur.is_zero());

    let cooldown_group = def
        .cooldown_group
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let cooldown_bypass_permission = def
        .cooldown_bypass_permission
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let bedrock_image = def
        .bedrock_image
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let dialog_url = def
        .dialog_url
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    CompiledButton {
        id: id.to_owned(),
        priority: def.priority.unwrap_or(0),
        material,
        amount: def.amount.unwrap_or(1).clamp(1, 99),
        name: def.name,
        lore: def.lore,
        glint: def.glint.unwrap_or(false),
        italic: def.italic,
        custom_model_data: def.custom_model_data,
        item_model: def.item_model,
        skull_texture: def.skull_texture,
        skull_owner: def.skull_owner,
        dyed_color: def.dyed_color,
        hide_tooltip: def.hide_tooltip.unwrap_or(false),
        hide_attributes: def.hide_attributes.unwrap_or(false),
        unbreakable: def.unbreakable.unwrap_or(false),
        enchantments,
        bedrock_image,
        bedrock_hidden: def.bedrock_hidden.unwrap_or(false),
        dialog_url,
        dialog_width: def.dialog_width,
        dialog_hidden: def.dialog_hidden.unwrap_or(false),
        frames,
        frame_interval_ticks,
        cooldown,
        cooldown_group,
        cooldown_bypass_permission,
        cooldown_message: def.cooldown_message,
        cooldown_actions: def.cooldown_actions.unwrap_or_default(),
        view_requirement: def.view_requirement,
        click_requirement: def.click_requirement,
        left_click_requirement: def.left_click_requirement,
        right_click_requirement: def.right_click_requirement,
        shift_left_click_requirement: def.shift_left_click_requirement,
        shift_right_click_requirement: def.shift_right_click_requirement,
        middle_click_requirement: def.middle_click_requirement,
        click_actions: def.click_actions.unwrap_or_default(),
        left_click_actions: def.left_click_actions,
        right_click_actions: def.right_click_actions,
        shift_left_click_actions: def.shift_left_click_actions,
        shift_right_click_actions: def.shift_right_click_actions,
        middle_click_actions: def.middle_click_actions,
    }
}

fn compile_frame(f: ButtonFrameDef) -> CompiledButtonFrame {
    CompiledButtonFrame {
        material: f.material,
        amount: f.amount.map(|a| a.clamp(1, 99)),
        name: f.name,
        lore: f.lore,
        glint: f.glint,
        italic: f.italic,
        custom_model_data: f.custom_model_data,
        item_model: f.item_model,
        skull_texture: f.skull_texture,
        skull_owner: f.skull_owner,
        dyed_color: f.dyed_color,
        hide_tooltip: f.hide_tooltip,
        hide_attributes: f.hide_attributes,
        unbreakable: f.unbreakable,
        enchantments: f.enchantments.map(|m| m.into_iter().collect()),
    }
}

fn collect_button_placeholders(btn: &CompiledButton, out: &mut Vec<String>) {
    out.extend(extract_placeholders(&btn.material));
    if let Some(ref name) = btn.name {
        for text in name.all_texts() {
            out.extend(extract_placeholders(text));
        }
    }
    if let Some(ref lore) = btn.lore {
        for line in lore.all_lines() {
            out.extend(extract_placeholders(line));
        }
    }
    if let Some(ref owner) = btn.skull_owner {
        out.extend(extract_placeholders(owner));
    }
    if let Some(ref tex) = btn.skull_texture {
        out.extend(extract_placeholders(tex));
    }
    if let Some(ref model) = btn.item_model {
        out.extend(extract_placeholders(model));
    }
    if let Some(ref color) = btn.dyed_color {
        out.extend(extract_placeholders(color));
    }
    if let Some(ref img) = btn.bedrock_image {
        out.extend(extract_placeholders(img));
    }
    if let Some(ref url) = btn.dialog_url {
        out.extend(extract_placeholders(url));
    }
    if let Some(ref msg) = btn.cooldown_message {
        for text in msg.all_texts() {
            out.extend(extract_placeholders(text));
        }
    }
    for act in &btn.cooldown_actions {
        out.extend(extract_placeholders(act));
    }

    for frame in &btn.frames {
        if let Some(ref mat) = frame.material {
            out.extend(extract_placeholders(mat));
        }
        if let Some(ref name) = frame.name {
            for text in name.all_texts() {
                out.extend(extract_placeholders(text));
            }
        }
        if let Some(ref lore) = frame.lore {
            for line in lore.all_lines() {
                out.extend(extract_placeholders(line));
            }
        }
        if let Some(ref owner) = frame.skull_owner {
            out.extend(extract_placeholders(owner));
        }
        if let Some(ref tex) = frame.skull_texture {
            out.extend(extract_placeholders(tex));
        }
        if let Some(ref model) = frame.item_model {
            out.extend(extract_placeholders(model));
        }
        if let Some(ref color) = frame.dyed_color {
            out.extend(extract_placeholders(color));
        }
    }

    for block in [
        &btn.view_requirement,
        &btn.click_requirement,
        &btn.left_click_requirement,
        &btn.right_click_requirement,
        &btn.shift_left_click_requirement,
        &btn.shift_right_click_requirement,
        &btn.middle_click_requirement,
    ]
    .into_iter()
    .flatten()
    {
        collect_block_placeholders(block, out);
    }

    for act in &btn.click_actions {
        out.extend(extract_placeholders(act));
    }
    for opt_list in [
        &btn.left_click_actions,
        &btn.right_click_actions,
        &btn.shift_left_click_actions,
        &btn.shift_right_click_actions,
        &btn.middle_click_actions,
    ]
    .into_iter()
    .flatten()
    {
        for act in opt_list {
            out.extend(extract_placeholders(act));
        }
    }
}

fn validate_button_def_actions_and_reqs(
    src: &str,
    btn: &ButtonDef,
    eco_cfg: &EconomyIntegrationConfig,
    report: &mut ValidationReport,
    pending_open_menu_refs: &mut Vec<(String, String)>,
    pending_template_item_refs: &mut Vec<(String, String)>,
) {
    if let Some(ref hex) = btn.dyed_color
        && !hex.contains('%')
        && exa_core::gui::parse_rgb_hex(hex).is_none()
    {
        report.error(src, format!("invalid hex color '{hex}' in 'dyed_color'"));
    }

    if let Some(ref url) = btn.dialog_url
        && !is_valid_url_or_placeholder(url)
    {
        report.error(src, format!("invalid URL '{url}' in 'dialog_url'"));
    }

    if let Some(ref spec) = btn.cooldown
        && let Err(err) = spec.to_duration()
    {
        report.error(src, err);
    }

    if let Some(ref frames) = btn.frames {
        for (idx, frame) in frames.iter().enumerate() {
            if let Some(ref hex) = frame.dyed_color
                && !hex.contains('%')
                && exa_core::gui::parse_rgb_hex(hex).is_none()
            {
                report.error(
                    format!("{src}.frames[{idx}]"),
                    format!("invalid hex color '{hex}' in 'dyed_color'"),
                );
            }
        }
    }

    let req_blocks = [
        ("view_requirement", &btn.view_requirement),
        ("click_requirement", &btn.click_requirement),
        ("left_click_requirement", &btn.left_click_requirement),
        ("right_click_requirement", &btn.right_click_requirement),
        (
            "shift_left_click_requirement",
            &btn.shift_left_click_requirement,
        ),
        (
            "shift_right_click_requirement",
            &btn.shift_right_click_requirement,
        ),
        ("middle_click_requirement", &btn.middle_click_requirement),
    ];
    for (field, opt_block) in req_blocks {
        if let Some(block) = opt_block {
            validate_req_block(
                &format!("{src}.{field}"),
                block,
                eco_cfg,
                report,
                pending_open_menu_refs,
                pending_template_item_refs,
            );
        }
    }

    let action_lists = [
        ("click_actions", &btn.click_actions),
        ("left_click_actions", &btn.left_click_actions),
        ("right_click_actions", &btn.right_click_actions),
        ("shift_left_click_actions", &btn.shift_left_click_actions),
        ("shift_right_click_actions", &btn.shift_right_click_actions),
        ("middle_click_actions", &btn.middle_click_actions),
        ("cooldown_actions", &btn.cooldown_actions),
    ];
    for (field, opt_list) in action_lists {
        if let Some(list) = opt_list {
            validate_action_list(
                &format!("{src}.{field}"),
                list,
                eco_cfg,
                report,
                pending_open_menu_refs,
                pending_template_item_refs,
            );
        }
    }
}

fn validate_req_block(
    src: &str,
    block: &RequirementBlock,
    eco_cfg: &EconomyIntegrationConfig,
    report: &mut ValidationReport,
    pending_open_menu_refs: &mut Vec<(String, String)>,
    pending_template_item_refs: &mut Vec<(String, String)>,
) {
    for req in &block.requirements {
        for err in validate_requirement(req, eco_cfg) {
            report.error(src, err);
        }
    }
    validate_action_list(
        &format!("{src}.deny_actions"),
        &block.deny_actions,
        eco_cfg,
        report,
        pending_open_menu_refs,
        pending_template_item_refs,
    );
}

fn validate_action_list(
    src: &str,
    actions: &[String],
    eco_cfg: &EconomyIntegrationConfig,
    report: &mut ValidationReport,
    pending_open_menu_refs: &mut Vec<(String, String)>,
    pending_template_item_refs: &mut Vec<(String, String)>,
) {
    let mut seen_terminal = false;
    for (idx, raw) in actions.iter().enumerate() {
        if seen_terminal {
            report.warn(
                src,
                format!("action #{} ('{raw}') is unreachable after a terminal action", idx + 1),
            );
            seen_terminal = false;
        }
        match parse_action(raw) {
            Ok(parsed) => {
                if parsed.is_terminal() && idx + 1 < actions.len() {
                    seen_terminal = true;
                }
                match parsed {
                    ParsedAction::OpenMenu { menu_id, .. } => {
                        pending_open_menu_refs.push((src.to_owned(), menu_id));
                    }
                    ParsedAction::GiveItem { material, .. }
                    | ParsedAction::DeliverItem { material, .. } => {
                        if let Some(tpl) = material.strip_prefix(TEMPLATE_ITEM_PREFIX) {
                            pending_template_item_refs.push((src.to_owned(), tpl.to_owned()));
                        }
                    }
                    ParsedAction::TakeMoney { amount, currency }
                    | ParsedAction::GiveMoney { amount, currency } => {
                        if !amount.contains('%')
                            && parse_money_amount(&amount, eco_cfg, currency.as_deref()).is_none()
                        {
                            report.error(
                                src,
                                format!("invalid positive money amount '{amount}' in '{raw}'"),
                            );
                        }
                    }
                    ParsedAction::ConsoleCommand(_) => {
                        report.warn(
                            src,
                            "[console] is not yet supported by Pumpkin host API; consider [player] or native actions",
                        );
                    }
                    _ => {}
                }
            }
            Err(err) => {
                report.error(src, err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use exa_core::config::{LoadedConfigFile, parse_jsonc};

    use super::*;
    use crate::config::{
        DEFAULT_INFO_DIALOG_MENU_JSONC, DEFAULT_MAIN_MENU_JSONC, DEFAULT_SHOP_HUB_MENU_JSONC,
        DEFAULT_TEMPLATES_JSONC,
    };

    #[test]
    fn default_menus_compile_with_zero_issues() {
        let tpl: TemplatesFile = parse_jsonc(DEFAULT_TEMPLATES_JSONC).unwrap();
        let main_def: MenuFileDef = parse_jsonc(DEFAULT_MAIN_MENU_JSONC).unwrap();
        let shop_def: MenuFileDef = parse_jsonc(DEFAULT_SHOP_HUB_MENU_JSONC).unwrap();
        let info_def: MenuFileDef = parse_jsonc(DEFAULT_INFO_DIALOG_MENU_JSONC).unwrap();

        let loaded = vec![
            LoadedConfigFile {
                id: "main".to_owned(),
                relative_path: "menus/main.jsonc".to_owned(),
                value: main_def,
            },
            LoadedConfigFile {
                id: "shop_hub".to_owned(),
                relative_path: "menus/shop_hub.jsonc".to_owned(),
                value: shop_def,
            },
            LoadedConfigFile {
                id: "info_dialog".to_owned(),
                relative_path: "menus/info_dialog.jsonc".to_owned(),
                value: info_def,
            },
        ];

        let eco = EconomyIntegrationConfig::default();
        let mut report = ValidationReport {
            templates_loaded: tpl.templates.len(),
            ..Default::default()
        };
        let catalog = compile_catalog(&tpl.templates, loaded, &eco, &mut report);

        assert!(
            report.is_clean(),
            "expected zero issues, got: {:?}",
            report.issues
        );
        assert_eq!(catalog.menus.len(), 3);
        assert_eq!(
            catalog.open_command_map.get("hub").map(String::as_str),
            Some("main")
        );
        assert_eq!(
            catalog.open_command_map.get("quickshop").map(String::as_str),
            Some("shop_hub")
        );
        assert_eq!(
            catalog
                .open_command_map
                .get("serverinfo")
                .map(String::as_str),
            Some("info_dialog")
        );

        let main = catalog.menus.get("main").unwrap();
        assert_eq!(main.tick_interval_ticks, Some(20));
        assert!(!main.animated_slots.is_empty());
        assert!(!main.cooldown_slots.is_empty());
        let p_layers = main.slot_layers.get(&10).expect("slot 10 should have P layers");
        assert_eq!(p_layers.len(), 2);
        assert_eq!(p_layers[0].id, "vip_profile");
        assert_eq!(p_layers[1].id, "default_profile");
        assert!(main.referenced_placeholders.contains(&"eco_balance_formatted".to_owned()));
        assert!(main.referenced_placeholders.contains(&"player_name".to_owned()));
    }

    #[test]
    fn tick_interval_uses_gcd_of_menu_and_frames() {
        assert_eq!(compute_tick_interval(&[]), None);
        assert_eq!(compute_tick_interval(&[40, 20]), Some(20));
        assert_eq!(compute_tick_interval(&[30, 20]), Some(10));
        assert_eq!(compute_tick_interval(&[15, 10]), Some(5));
    }

    #[test]
    fn validator_detects_broken_open_menu_oob_slots_and_unreachable_actions() {
        let raw = r#"{
            "title": "Broken",
            "size": "9x1",
            "args": ["target", "target"],
            "items": {
                "bad": {
                    "slot": 25,
                    "material": "minecraft:stone",
                    "dyed_color": "%team_color%",
                    "cooldown": "not_a_duration",
                    "dialog_url": "ftp://invalid",
                    "click_actions": [
                        "[give_item] @template:missing_tpl 1",
                        "[open_menu] nonexistent_menu",
                        "[message] unreachable!"
                    ]
                }
            }
        }"#;
        let def: MenuFileDef = parse_jsonc(raw).unwrap();
        let loaded = vec![LoadedConfigFile {
            id: "broken".to_owned(),
            relative_path: "menus/broken.jsonc".to_owned(),
            value: def,
        }];
        let mut report = ValidationReport::default();
        let _ = compile_catalog(
            &BTreeMap::new(),
            loaded,
            &EconomyIntegrationConfig::default(),
            &mut report,
        );
        assert!(report.error_count() >= 5, "issues: {:?}", report.issues);
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.severity == IssueSeverity::Warning && i.message.contains("unreachable")),
            "expected unreachable warning, got: {:?}",
            report.issues
        );
    }

    #[test]
    fn compiles_pagination_and_dyed_color_placeholder() {
        let raw = r#"{
            "title": "Paged (%page%/%max_page%)",
            "size": "9x3",
            "pagination": {
                "content_slots": ["10-16"],
                "source": "list",
                "items": [
                    { "id": "sword", "label": "Iron Sword" },
                    { "id": "bow", "label": "Hunter Bow" }
                ],
                "item_template": {
                    "material": "minecraft:leather_chestplate",
                    "dyed_color": "%item_color%",
                    "name": "&a%item_label%",
                    "click_actions": ["[message] Picked %item_id%"]
                }
            },
            "items": {
                "next": {
                    "slot": 26,
                    "material": "minecraft:arrow",
                    "name": "Next",
                    "click_actions": ["[next_page]"]
                }
            }
        }"#;
        let def: MenuFileDef = parse_jsonc(raw).unwrap();
        let loaded = vec![LoadedConfigFile {
            id: "paged".to_owned(),
            relative_path: "menus/paged.jsonc".to_owned(),
            value: def,
        }];
        let mut report = ValidationReport::default();
        let catalog = compile_catalog(
            &BTreeMap::new(),
            loaded,
            &EconomyIntegrationConfig::default(),
            &mut report,
        );
        assert!(report.is_clean(), "issues: {:?}", report.issues);
        let menu = catalog.menus.get("paged").unwrap();
        let pag = menu.pagination.as_ref().expect("pagination compiled");
        assert_eq!(pag.content_slots, vec![10, 11, 12, 13, 14, 15, 16]);
        assert!(menu.referenced_placeholders.contains(&"item_color".to_owned()));
    }
}
