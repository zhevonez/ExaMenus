use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use exa_core::config::parse_jsonc;
use exa_core::fs_safe::{SafeRead, SafeWrite};
use exa_core::gui::{
    ClickOutcome, ClickPolicy, GuiClickContext, GuiContext, GuiItemSpec, GuiScreen, GuiSlot,
};
use exa_core::item_snapshot::{ItemSnapshot, normalize_item_key};
use exa_core::prompts::{PromptCancelReason, PromptRequest};
use exa_core::text::legacy;
use pumpkin_plugin_api::common::ClickType;
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{Screen, Server, TextComponent};

use crate::actions::parse_action;
use crate::commands::{log_validation_report, sync_dynamic_open_commands};
use crate::menu_gui::{
    ExaMenusState, OpenMenuOptions, open_menu, reopen_active_menus_after_reload,
};
use crate::schema::{
    ButtonDef, DurationSpec, LocalizedLore, LocalizedString, MenuFileDef, MenuRenderMode,
    MenuScreenSize, SlotSpec, StringOrList, is_valid_url_or_placeholder,
};

const CANVAS_SLOTS_PER_PAGE: u32 = 45;
const EDITOR_PROMPT_TIMEOUT_SECS: u64 = 60;

/// Рабочий черновик редактируемого меню в `/em edit <menu>`.
struct EditorDraft {
    menu_id: String,
    source_path: String,
    def: MenuFileDef,
    dirty: bool,
    page: u32,
}

impl EditorDraft {
    fn effective_size(&self) -> MenuScreenSize {
        self.def
            .size
            .or_else(|| MenuScreenSize::from_rows(self.def.layout.len()))
            .unwrap_or(MenuScreenSize::Generic9x3)
    }

    fn slot_count(&self) -> u32 {
        self.effective_size().slot_count()
    }

    fn max_pages(&self) -> u32 {
        self.slot_count().div_ceil(CANVAS_SLOTS_PER_PAGE).max(1)
    }

    /// Возвращает все ключи кнопок в `def.items`, занимающих указанный слот,
    /// отсортированные по `(priority, key)`.
    fn find_all_button_keys_for_slot(&self, slot: u32) -> Vec<String> {
        let size = self.effective_size();
        let (grid_w, grid_h) = size.grid_dims();
        let layout_char = slot_char_in_layout(&self.def.layout, grid_w, grid_h, slot);

        let mut candidates: Vec<(i32, &String)> = Vec::new();
        for (key, btn) in &self.def.items {
            let matches_direct = btn.slot == Some(slot)
                || btn
                    .slots
                    .iter()
                    .any(|spec| spec.expand().is_ok_and(|list| list.contains(&slot)));
            let matches_layout = layout_char.is_some_and(|ch| {
                if let Some(ref lc) = btn.layout_char {
                    lc.chars().count() == 1 && lc.starts_with(ch)
                } else {
                    btn.slot.is_none()
                        && btn.slots.is_empty()
                        && key.chars().count() == 1
                        && key.starts_with(ch)
                }
            });

            if matches_direct || matches_layout {
                candidates.push((btn.priority.unwrap_or(0), key));
            }
        }

        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        candidates.into_iter().map(|(_, key)| key.clone()).collect()
    }

    /// Находит главный (наиболее приоритетный) ключ кнопки в указанном слоте.
    fn find_button_key_for_slot(&self, slot: u32) -> Option<String> {
        self.find_all_button_keys_for_slot(slot).into_iter().next()
    }

    /// Создаёт новую кнопку в указанном слоте с заданным приоритетом и возвращает её ключ.
    fn create_button_at_slot_with_priority(
        &mut self,
        slot: u32,
        material: String,
        priority: i32,
    ) -> String {
        let mut key = format!("slot_{slot}");
        let mut suffix = 1u32;
        while self.def.items.contains_key(&key) {
            key = format!("slot_{slot}_{suffix}");
            suffix += 1;
        }
        let btn = ButtonDef {
            slot: Some(slot),
            priority: if priority == 0 { None } else { Some(priority) },
            material: Some(normalize_item_key(&material)),
            name: Some(LocalizedString::Plain(format!("&eButton #{slot}"))),
            ..ButtonDef::default()
        };
        self.def.items.insert(key.clone(), btn);
        self.dirty = true;
        key
    }

    /// Создаёт новую кнопку в указанном слоте (приоритет 0) и возвращает её ключ.
    fn create_button_at_slot(&mut self, slot: u32, material: String) -> String {
        self.create_button_at_slot_with_priority(slot, material, 0)
    }

    /// Удаляет кнопку из конкретного слота:
    /// - для одиночного `slot` удаляет кнопку целиком;
    /// - для `slots: [...]` (включая диапазоны `"0-8"`) вырезает ТОЛЬКО выбранный слот;
    /// - для кнопок из `layout` заменяет ровно эту ячейку на `.`.
    fn remove_button_from_slot(&mut self, slot: u32, btn_key: &str) {
        let (grid_w, grid_h) = self.effective_size().grid_dims();
        let layout_char = slot_char_in_layout(&self.def.layout, grid_w, grid_h, slot);

        let Some(btn_clone) = self.def.items.get(btn_key).cloned() else {
            return;
        };

        let matches_layout = layout_char.is_some_and(|ch| {
            if let Some(ref lc) = btn_clone.layout_char {
                lc.chars().count() == 1 && lc.starts_with(ch)
            } else {
                btn_clone.slot.is_none()
                    && btn_clone.slots.is_empty()
                    && btn_key.chars().count() == 1
                    && btn_key.starts_with(ch)
            }
        });

        let has_direct_slots = btn_clone.slot.is_some() || !btn_clone.slots.is_empty();
        if has_direct_slots {
            let mut expanded = BTreeSet::new();
            if let Some(s) = btn_clone.slot {
                expanded.insert(s);
            }
            for spec in &btn_clone.slots {
                if let Ok(list) = spec.expand() {
                    expanded.extend(list);
                }
            }

            if expanded.remove(&slot) {
                if expanded.is_empty() && !matches_layout {
                    self.def.items.remove(btn_key);
                } else if let Some(btn_mut) = self.def.items.get_mut(btn_key) {
                    if expanded.is_empty() {
                        btn_mut.slot = None;
                        btn_mut.slots.clear();
                    } else if expanded.len() == 1 {
                        let only = *expanded.iter().next().unwrap_or(&0);
                        btn_mut.slot = Some(only);
                        btn_mut.slots.clear();
                    } else {
                        btn_mut.slot = None;
                        btn_mut.slots = compact_slot_specs(&expanded);
                    }
                }
                self.dirty = true;
                return;
            }
        }

        // Если слот пришёл из ASCII-сетки `layout`, заменяем ровно эту клетку на `.`
        let row = (slot as usize) / grid_w;
        let col = (slot as usize) % grid_w;
        if matches_layout
            && row < grid_h
            && let Some(row_str) = self.def.layout.get_mut(row)
        {
            let mut chars: Vec<char> = row_str.chars().collect();
            if col < chars.len() {
                chars[col] = '.';
                *row_str = chars.into_iter().collect();
                self.dirty = true;
                return;
            }
        }

        // Запасной вариант — удаляем ключ целиком
        self.def.items.remove(btn_key);
        self.dirty = true;
    }
}

/// Сворачивает отсортированный набор слотов обратно в компактный список `SlotSpec` (`Single` / `"a-b"`).
fn compact_slot_specs(slots: &BTreeSet<u32>) -> Vec<SlotSpec> {
    let mut out = Vec::new();
    let mut iter = slots.iter().copied();
    let Some(mut start) = iter.next() else {
        return out;
    };
    let mut end = start;

    for s in iter {
        if s == end + 1 {
            end = s;
        } else {
            push_slot_range(&mut out, start, end);
            start = s;
            end = s;
        }
    }
    push_slot_range(&mut out, start, end);
    out
}

fn push_slot_range(out: &mut Vec<SlotSpec>, start: u32, end: u32) {
    if start == end {
        out.push(SlotSpec::Single(start));
    } else if end == start + 1 {
        out.push(SlotSpec::Single(start));
        out.push(SlotSpec::Single(end));
    } else {
        out.push(SlotSpec::Range(format!("{start}-{end}")));
    }
}

fn slot_char_in_layout(layout: &[String], grid_w: usize, grid_h: usize, slot: u32) -> Option<char> {
    if layout.is_empty() || grid_w == 0 {
        return None;
    }
    let row = (slot as usize) / grid_w;
    let col = (slot as usize) % grid_w;
    if row >= grid_h {
        return None;
    }
    let ch = layout.get(row)?.chars().nth(col)?;
    if ch == '.' || ch == ' ' {
        None
    } else {
        Some(ch)
    }
}

fn validate_menu_id(raw_id: &str) -> Result<String, String> {
    let id = raw_id.trim().to_ascii_lowercase();
    if id.is_empty()
        || id.len() > 48
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("Menu ID must contain only ASCII letters, digits, '_' or '-'".to_owned());
    }
    Ok(id)
}

fn menu_rel_path(menus_dir: &str, id: &str) -> String {
    let trimmed = menus_dir.trim_matches('/');
    if trimmed.is_empty() {
        format!("{id}.jsonc")
    } else {
        format!("{trimmed}/{id}.jsonc")
    }
}

/// Создаёт новый файл меню `menus/<id>.jsonc`, перезагружает реестр и возвращает нормализованный ID.
pub fn create_new_menu(
    state: &Arc<ExaMenusState>,
    raw_id: &str,
    size: MenuScreenSize,
) -> Result<String, String> {
    let id = validate_menu_id(raw_id)?;
    if state.registry.get_menu(&id).is_some() {
        return Err(format!("Menu '{id}' already exists"));
    }

    let cfg = state.config();
    let rel_path = menu_rel_path(&cfg.general.menus_dir, &id);

    let mut items = BTreeMap::new();
    let close_slot = size.slot_count().saturating_sub(1);
    items.insert(
        "close".to_owned(),
        ButtonDef {
            template: Some("close_button".to_owned()),
            slot: Some(close_slot),
            ..ButtonDef::default()
        },
    );

    let def = MenuFileDef {
        title: LocalizedString::Plain(format!("&6&l{id}")),
        size: Some(size),
        render_mode: MenuRenderMode::Auto,
        items,
        ..MenuFileDef::default()
    };

    let serialized = serde_json::to_string_pretty(&def)
        .map_err(|e| format!("failed to serialize menu: {e}"))?;

    match state.app.fs.write_string_atomic(&rel_path, &serialized) {
        Ok(SafeWrite::Written) => {}
        Ok(SafeWrite::PermissionDenied) => {
            return Err(format!("permission denied writing '{rel_path}'"));
        }
        Err(err) => return Err(format!("failed to write '{rel_path}': {err}")),
    }

    let report = state.registry.reload(&state.app.fs, &cfg);
    log_validation_report(&report);
    Ok(id)
}

/// Клонирует существующее меню `source_id` в `menus/<new_id>.jsonc` (сбрасывая `open_command` во избежание конфликта).
pub fn clone_menu_file(
    state: &Arc<ExaMenusState>,
    source_id: &str,
    raw_new_id: &str,
) -> Result<String, String> {
    let Some(compiled) = state.registry.get_menu(source_id) else {
        return Err(format!("Source menu '{source_id}' not found"));
    };

    let new_id = validate_menu_id(raw_new_id)?;
    if state.registry.get_menu(&new_id).is_some() {
        return Err(format!("Menu '{new_id}' already exists"));
    }

    let raw = match state.app.fs.read_string(&compiled.source_path) {
        Ok(SafeRead::Found(text)) => text,
        Ok(SafeRead::NotFound) => {
            return Err(format!("Menu file '{}' was not found", compiled.source_path));
        }
        Ok(SafeRead::PermissionDenied) => {
            return Err(format!(
                "Permission denied reading '{}'",
                compiled.source_path
            ));
        }
        Err(err) => return Err(format!("Failed to read '{}': {err}", compiled.source_path)),
    };

    let mut def: MenuFileDef = parse_jsonc(&raw)
        .map_err(|e| format!("Failed to parse '{}': {e}", compiled.source_path))?;
    // Убираем open_command, чтобы клон не конфликтовал с оригиналом
    def.open_command = StringOrList::Empty;

    let cfg = state.config();
    let rel_path = menu_rel_path(&cfg.general.menus_dir, &new_id);
    let serialized = serde_json::to_string_pretty(&def)
        .map_err(|e| format!("Failed to serialize cloned menu: {e}"))?;

    match state.app.fs.write_string_atomic(&rel_path, &serialized) {
        Ok(SafeWrite::Written) => {}
        Ok(SafeWrite::PermissionDenied) => {
            return Err(format!("Permission denied writing '{rel_path}'"));
        }
        Err(err) => return Err(format!("Failed to write '{rel_path}': {err}")),
    }

    let report = state.registry.reload(&state.app.fs, &cfg);
    log_validation_report(&report);
    Ok(new_id)
}

/// Открывает внутриигровой визуальный редактор `/em edit <menu>` для игрока.
pub async fn open_menu_editor(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    menu_id: &str,
) -> Result<(), String> {
    let Some(compiled) = state.registry.get_menu(menu_id) else {
        return Err(format!("Menu '{menu_id}' not found"));
    };

    let raw = match state.app.fs.read_string(&compiled.source_path) {
        Ok(SafeRead::Found(text)) => text,
        Ok(SafeRead::NotFound) => {
            return Err(format!("Menu file '{}' was not found", compiled.source_path));
        }
        Ok(SafeRead::PermissionDenied) => {
            return Err(format!(
                "Permission denied reading '{}'",
                compiled.source_path
            ));
        }
        Err(err) => return Err(format!("Failed to read '{}': {err}", compiled.source_path)),
    };

    let def: MenuFileDef = parse_jsonc(&raw)
        .map_err(|e| format!("Failed to parse '{}': {e}", compiled.source_path))?;

    let draft = Arc::new(Mutex::new(EditorDraft {
        menu_id: compiled.id.clone(),
        source_path: compiled.source_path.clone(),
        def,
        dirty: false,
        page: 0,
    }));

    if let Some(gui) = state.app.gui() {
        let locale = state.app.player_langs.resolve_for_player(player);
        let screen = MenuEditorScreen {
            state: Arc::clone(state),
            draft,
            locale,
        };
        gui.open(server, player, screen).await;
    }

    Ok(())
}

async fn save_draft_to_disk(
    state: &Arc<ExaMenusState>,
    server: &Server,
    draft: &Arc<Mutex<EditorDraft>>,
) -> Result<(String, usize, usize, bool), String> {
    let (source_path, serialized) = {
        let guard = draft.lock().unwrap_or_else(PoisonError::into_inner);
        let json = serde_json::to_string_pretty(&guard.def)
            .map_err(|e| format!("Failed to serialize menu: {e}"))?;
        (guard.source_path.clone(), json)
    };

    // Создаём однократный бэкап `<file>.bak` перед первой перезаписью (сохраняет ручные комментарии JSONC)
    let bak_path = format!("{source_path}.bak");
    let mut created_backup = false;
    if !state.app.fs.exists(&bak_path)
        && let Ok(SafeRead::Found(original_raw)) = state.app.fs.read_string(&source_path)
        && matches!(
            state.app.fs.write_string_atomic(&bak_path, &original_raw),
            Ok(SafeWrite::Written)
        )
    {
        created_backup = true;
    }

    match state.app.fs.write_string_atomic(&source_path, &serialized) {
        Ok(SafeWrite::Written) => {}
        Ok(SafeWrite::PermissionDenied) => {
            return Err(format!("Permission denied writing '{source_path}'"));
        }
        Err(err) => return Err(format!("Failed to write '{source_path}': {err}")),
    }

    {
        let mut guard = draft.lock().unwrap_or_else(PoisonError::into_inner);
        guard.dirty = false;
    }

    let cfg = state.config();
    let report = state.registry.reload(&state.app.fs, &cfg);
    log_validation_report(&report);
    sync_dynamic_open_commands(state).await;
    reopen_active_menus_after_reload(state, server).await;

    Ok((
        source_path,
        report.error_count(),
        report.warning_count(),
        created_backup,
    ))
}

/// Главный холст редактора меню (9x6: строки 0..4 — слоты меню, строка 5 — панель инструментов).
struct MenuEditorScreen {
    state: Arc<ExaMenusState>,
    draft: Arc<Mutex<EditorDraft>>,
    locale: String,
}

impl GuiScreen for MenuEditorScreen {
    fn screen_type(&self) -> Screen {
        Screen::Generic9x6
    }

    fn title(&self, _ctx: &GuiContext<'_>) -> TextComponent {
        let guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
        let dirty_mark = if guard.dirty { "&c*" } else { "" };
        let page_info = if guard.max_pages() > 1 {
            format!(" &8({}/{})", guard.page + 1, guard.max_pages())
        } else {
            String::new()
        };
        legacy(&format!(
            "&6[Edit] &f{}{dirty_mark}{page_info}",
            guard.menu_id
        ))
    }

    fn policy(&self) -> ClickPolicy {
        ClickPolicy::ReadOnly
    }

    fn click_cooldown(&self) -> Option<Duration> {
        Some(Duration::from_millis(120))
    }

    async fn render(&self, _ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)> {
        let def_loc = self.state.app.i18n.default_locale();
        let guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
        let slot_count = guard.slot_count();
        let page_offset = guard.page * CANVAS_SLOTS_PER_PAGE;
        let mut out = Vec::with_capacity(54);

        // Холст редактируемых слотов (0..45)
        for display_slot in 0..CANVAS_SLOTS_PER_PAGE {
            let menu_slot = page_offset + display_slot;
            if menu_slot >= slot_count {
                out.push((display_slot, GuiSlot::Empty));
                continue;
            }

            let layers = guard.find_all_button_keys_for_slot(menu_slot);
            if let Some(btn_key) = layers.first()
                && let Some(raw_btn) = guard.def.items.get(btn_key)
            {
                let resolved = self.state.registry.resolve_button_for_preview(raw_btn);
                let mat = resolved
                    .material
                    .as_deref()
                    .map(normalize_item_key)
                    .unwrap_or_else(|| "minecraft:stone".to_owned());
                let name = resolved
                    .name
                    .as_ref()
                    .map(|n| n.resolve(&self.locale, &def_loc).to_owned())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("&f{btn_key}"));
                let mut spec = GuiItemSpec::new(mat, resolved.amount.unwrap_or(1).clamp(1, 99))
                    .name(name)
                    .glint(resolved.glint.unwrap_or(false))
                    .hide_tooltip(false);

                if let Some(ref lore) = resolved.lore {
                    for line in lore.resolve(&self.locale, &def_loc) {
                        spec = spec.add_lore(line.clone());
                    }
                }
                spec = spec
                    .add_lore("&8────────────────────")
                    .add_lore(format!(
                        "&eKey: &f{btn_key} &8| &7Slot: &e{menu_slot} &8| &7P: &e{}",
                        raw_btn.priority.unwrap_or(0)
                    ));
                if let Some(ref tpl) = raw_btn.template {
                    let hint = self.state.app.i18n.tr(
                        &self.locale,
                        "editor.template_hint",
                        &[("template", tpl.as_str())],
                    );
                    spec = spec.add_lore(hint);
                }
                if layers.len() > 1 {
                    let count_s = layers.len().to_string();
                    let hint = self.state.app.i18n.tr(
                        &self.locale,
                        "editor.layers_count",
                        &[("count", count_s.as_str())],
                    );
                    spec = spec.add_lore(hint);
                }
                spec = spec
                    .add_lore("&aLeft-Click: &fEdit button")
                    .add_lore("&cShift-Right: &fRemove from slot");
                out.push((display_slot, GuiSlot::Spec(spec)));
            } else {
                let spec = GuiItemSpec::new("minecraft:light_gray_stained_glass_pane", 1)
                    .name(format!("&7Slot #{menu_slot} &8(Empty)"))
                    .lore(vec![
                        "&aLeft-Click: &fCreate button".to_owned(),
                        "&eRight-Click: &fUse item in main hand".to_owned(),
                    ]);
                out.push((display_slot, GuiSlot::Spec(spec)));
            }
        }

        // Панель инструментов (строка 5: слоты 45..54)
        let title_str = guard.def.title.resolve(&self.locale, &def_loc).to_owned();
        let size_label = guard.effective_size().label();
        let mode_label = guard.def.render_mode.label();
        let open_cmds = guard.def.open_command.clone().into_vec();
        let open_cmd_label = if open_cmds.is_empty() {
            "none".to_owned()
        } else {
            open_cmds.join(", ")
        };
        let refresh_label = guard
            .def
            .update_interval_ticks
            .map_or_else(|| "off".to_owned(), |t| format!("{t}t"));

        out.push((
            45,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:name_tag", 1)
                    .name("&e&lEdit Title")
                    .lore(vec![
                        format!("&7Current: &r{title_str}"),
                        format!("&8Locale: &7{}", self.locale),
                        "&aClick to enter new title in chat".to_owned(),
                    ]),
            ),
        ));
        out.push((
            46,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:chest", 1)
                    .name("&e&lContainer Size")
                    .lore(vec![
                        format!("&7Current: &f{size_label} &8({slot_count} slots)"),
                        "&aClick to cycle size".to_owned(),
                    ]),
            ),
        ));
        out.push((
            47,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:ender_eye", 1)
                    .name("&b&lRender Mode")
                    .lore(vec![
                        format!("&7Current: &f{mode_label}"),
                        "&8auto / inventory / bedrock_form / java_dialog".to_owned(),
                        "&aClick to cycle render mode".to_owned(),
                    ]),
            ),
        ));
        out.push((
            48,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:command_block", 1)
                    .name("&6&lOpen Command")
                    .lore(vec![
                        format!("&7Current: &f{open_cmd_label}"),
                        "&aClick to set commands (or 'none')".to_owned(),
                    ]),
            ),
        ));
        out.push((
            49,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:clock", 1)
                    .name("&a&lAuto-Refresh")
                    .lore(vec![
                        format!("&7Interval: &f{refresh_label}"),
                        "&aClick to set ticks (e.g. 40, or 0)".to_owned(),
                    ]),
            ),
        ));

        if guard.max_pages() > 1 {
            out.push((
                50,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:paper", 1)
                        .name(format!(
                            "&f&lCanvas Page &8({}/{})",
                            guard.page + 1,
                            guard.max_pages()
                        ))
                        .lore(vec!["&aClick to switch page".to_owned()]),
                ),
            ));
        } else {
            out.push((
                50,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:gray_stained_glass_pane", 1)
                        .name(" ")
                        .hide_tooltip(true),
                ),
            ));
        }

        let save_mat = if guard.dirty {
            "minecraft:emerald_block"
        } else {
            "minecraft:lime_dye"
        };
        let save_name = if guard.dirty {
            "&a&lSave & Reload &c(Unsaved!)"
        } else {
            "&a&lSave & Reload &7(Saved)"
        };
        out.push((
            51,
            GuiSlot::Spec(
                GuiItemSpec::new(save_mat, 1)
                    .name(save_name)
                    .glint(guard.dirty)
                    .lore(vec![
                        format!("&7File: &f{}", guard.source_path),
                        "&aClick to write JSON and reload catalog".to_owned(),
                    ]),
            ),
        ));
        out.push((
            52,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:spyglass", 1)
                    .name("&d&lPreview Menu")
                    .lore(vec!["&7Saves and opens /em preview".to_owned()]),
            ),
        ));
        out.push((
            53,
            GuiSlot::Spec(
                GuiItemSpec::new("minecraft:barrier", 1)
                    .name("&c&lClose Editor")
                    .lore(vec!["&7Close without saving unsaved edits".to_owned()]),
            ),
        ));

        out
    }

    async fn on_click(&self, ctx: &GuiClickContext<'_>) -> ClickOutcome {
        if !ctx.is_top_inventory() {
            return ClickOutcome::Cancel;
        }
        let slot = ctx.raw_slot as u32;

        // Клик по холсту слотов меню (0..45)
        if slot < CANVAS_SLOTS_PER_PAGE {
            let (menu_slot, slot_count, existing_key) = {
                let guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                let ms = guard.page * CANVAS_SLOTS_PER_PAGE + slot;
                (ms, guard.slot_count(), guard.find_button_key_for_slot(ms))
            };
            if menu_slot >= slot_count {
                return ClickOutcome::Cancel;
            }

            if let Some(btn_key) = existing_key {
                if ctx.click_type == ClickType::ShiftRight {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.remove_button_from_slot(menu_slot, &btn_key);
                    return ClickOutcome::CancelAndRefresh;
                }
                return ClickOutcome::reopen(SlotEditorScreen {
                    state: Arc::clone(&self.state),
                    draft: Arc::clone(&self.draft),
                    menu_slot,
                    button_key: btn_key,
                    locale: self.locale.clone(),
                });
            }

            // Пустой слот: Right-Click — взять предмет из основной руки, Left-Click — создать камень
            let held_mat = if ctx.click_type == ClickType::Right {
                read_main_hand_material(ctx.player).await
            } else {
                None
            };
            let mat = held_mat.unwrap_or_else(|| "minecraft:stone".to_owned());
            let new_key = {
                let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                guard.create_button_at_slot(menu_slot, mat)
            };
            return ClickOutcome::reopen(SlotEditorScreen {
                state: Arc::clone(&self.state),
                draft: Arc::clone(&self.draft),
                menu_slot,
                button_key: new_key,
                locale: self.locale.clone(),
            });
        }

        // Панель инструментов (45..54)
        match slot {
            45 => {
                let loc = self.locale.clone();
                ask_editor_input(
                    Arc::clone(&self.state),
                    ctx.player,
                    Arc::clone(&self.draft),
                    None,
                    self.locale.clone(),
                    "&eEnter new menu title (& codes and %placeholders% supported):",
                    move |draft, reply| {
                        draft.def.title.set_for_locale(&loc, reply);
                        draft.dirty = true;
                        Ok(())
                    },
                )
                .await;
                ClickOutcome::Cancel
            }
            46 => {
                {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    let next = guard.effective_size().next_cycle();
                    guard.def.size = Some(next);
                    guard.page = guard.page.min(guard.max_pages().saturating_sub(1));
                    guard.dirty = true;
                }
                ClickOutcome::CancelAndRefresh
            }
            47 => {
                {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.def.render_mode = guard.def.render_mode.next_cycle();
                    guard.dirty = true;
                }
                ClickOutcome::CancelAndRefresh
            }
            48 => {
                ask_editor_input(
                    Arc::clone(&self.state),
                    ctx.player,
                    Arc::clone(&self.draft),
                    None,
                    self.locale.clone(),
                    "&6Enter open command(s) separated by space (or 'none' to clear):",
                    |draft, reply| {
                        if reply.eq_ignore_ascii_case("none") || reply.eq_ignore_ascii_case("clear")
                        {
                            draft.def.open_command = StringOrList::Empty;
                        } else {
                            let cmds: Vec<String> = reply
                                .split_whitespace()
                                .map(|s| s.trim_start_matches('/').to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                                .collect();
                            draft.def.open_command = StringOrList::from_vec(cmds);
                        }
                        draft.dirty = true;
                        Ok(())
                    },
                )
                .await;
                ClickOutcome::Cancel
            }
            49 => {
                ask_editor_input(
                    Arc::clone(&self.state),
                    ctx.player,
                    Arc::clone(&self.draft),
                    None,
                    self.locale.clone(),
                    "&aEnter auto-refresh interval in ticks (e.g. 40, or 0 to disable):",
                    |draft, reply| {
                        let ticks: u64 = reply
                            .parse()
                            .map_err(|_| format!("Invalid tick count '{reply}'"))?;
                        draft.def.update_interval_ticks = if ticks == 0 { None } else { Some(ticks) };
                        draft.dirty = true;
                        Ok(())
                    },
                )
                .await;
                ClickOutcome::Cancel
            }
            50 => {
                {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.max_pages() > 1 {
                        guard.page = (guard.page + 1) % guard.max_pages();
                    }
                }
                ClickOutcome::CancelAndRefresh
            }
            51 => {
                match save_draft_to_disk(&self.state, ctx.server, &self.draft).await {
                    Ok((path, errs, warns, created_bak)) => {
                        let errs_s = errs.to_string();
                        let warns_s = warns.to_string();
                        let msg = self.state.app.i18n.tr(
                            &self.locale,
                            "editor.saved",
                            &[
                                ("path", path.as_str()),
                                ("errors", errs_s.as_str()),
                                ("warnings", warns_s.as_str()),
                            ],
                        );
                        ctx.player
                            .send_system_message(self.state.app.prefix().legacy(&msg), false);
                        if created_bak {
                            let bak_path = format!("{path}.bak");
                            let bak_msg = self.state.app.i18n.tr(
                                &self.locale,
                                "editor.backup_created",
                                &[("path", bak_path.as_str())],
                            );
                            ctx.player.send_system_message(
                                self.state.app.prefix().legacy(&bak_msg),
                                false,
                            );
                        }
                    }
                    Err(err) => {
                        let msg = self.state.app.i18n.tr(
                            &self.locale,
                            "editor.save_failed",
                            &[("error", err.as_str())],
                        );
                        ctx.player
                            .send_system_message(self.state.app.prefix().legacy(&msg), false);
                    }
                }
                ClickOutcome::CancelAndRefresh
            }
            52 => {
                let dirty = self
                    .draft
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .dirty;
                if dirty {
                    let _ = save_draft_to_disk(&self.state, ctx.server, &self.draft).await;
                }
                let menu_id = self
                    .draft
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .menu_id
                    .clone();
                let st = Arc::clone(&self.state);
                let uuid = ctx.player_uuid;
                let _ = pumpkin_plugin_api::scheduler::schedule_delayed_task(1, move |srv| async move {
                    if let Some(p) = srv.get_player_by_uuid(uuid.to_wit()) {
                        let _ = open_menu(&st, &srv, &p, &menu_id, OpenMenuOptions::preview(None, Vec::new())).await;
                    }
                });
                ClickOutcome::Close
            }
            53 => ClickOutcome::Close,
            _ => ClickOutcome::Cancel,
        }
    }
}

/// Экран редактирования конкретной кнопки меню (9x3).
struct SlotEditorScreen {
    state: Arc<ExaMenusState>,
    draft: Arc<Mutex<EditorDraft>>,
    menu_slot: u32,
    button_key: String,
    locale: String,
}

impl GuiScreen for SlotEditorScreen {
    fn screen_type(&self) -> Screen {
        Screen::Generic9x3
    }

    fn title(&self, _ctx: &GuiContext<'_>) -> TextComponent {
        legacy(&format!(
            "&6[Button] &f{} &8(Slot #{})",
            self.button_key, self.menu_slot
        ))
    }

    fn policy(&self) -> ClickPolicy {
        ClickPolicy::ReadOnly
    }

    fn click_cooldown(&self) -> Option<Duration> {
        Some(Duration::from_millis(120))
    }

    async fn render(&self, _ctx: &GuiContext<'_>) -> Vec<(u32, GuiSlot)> {
        let def_loc = self.state.app.i18n.default_locale();
        let guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
        let raw_btn = guard
            .def
            .items
            .get(&self.button_key)
            .cloned()
            .unwrap_or_default();
        let layers = guard.find_all_button_keys_for_slot(self.menu_slot);
        let layer_idx = layers
            .iter()
            .position(|k| k == &self.button_key)
            .map_or(1, |i| i + 1);
        let layer_total = layers.len().max(1);

        let resolved = self.state.registry.resolve_button_for_preview(&raw_btn);

        let mat = resolved
            .material
            .as_deref()
            .map(normalize_item_key)
            .unwrap_or_else(|| "minecraft:stone".to_owned());
        let amount = resolved.amount.unwrap_or(1).clamp(1, 99);
        let glint = resolved.glint.unwrap_or(false);
        let priority = raw_btn.priority.unwrap_or(0);
        let name_str = resolved
            .name
            .as_ref()
            .map(|n| n.resolve(&self.locale, &def_loc).to_owned())
            .unwrap_or_else(|| "&7(none)".to_owned());
        let lore_lines: Vec<String> = resolved
            .lore
            .as_ref()
            .map(|l| l.resolve(&self.locale, &def_loc).to_vec())
            .unwrap_or_default();
        let actions = raw_btn
            .click_actions
            .clone()
            .or_else(|| resolved.click_actions.clone())
            .unwrap_or_default();
        let cooldown_str = match raw_btn.cooldown.as_ref().or(resolved.cooldown.as_ref()) {
            Some(DurationSpec::Seconds(s)) => format!("{s}s"),
            Some(DurationSpec::Text(t)) => t.clone(),
            None => "none".to_owned(),
        };
        let dialog_url = raw_btn
            .dialog_url
            .as_deref()
            .or(resolved.dialog_url.as_deref())
            .unwrap_or("none");
        let bedrock_img = raw_btn
            .bedrock_image
            .as_deref()
            .or(resolved.bedrock_image.as_deref())
            .unwrap_or("none");

        // Слот 4: предпросмотр редактируемого предмета (с учётом наследования template)
        let mut preview = GuiItemSpec::new(mat.clone(), amount)
            .name(name_str.clone())
            .glint(glint)
            .hide_tooltip(false);
        if !lore_lines.is_empty() {
            preview = preview.lore(lore_lines.clone());
        }
        if let Some(ref tpl) = raw_btn.template {
            let hint = self.state.app.i18n.tr(
                &self.locale,
                "editor.template_hint",
                &[("template", tpl.as_str())],
            );
            preview = preview.add_lore(hint);
        }

        let mut lore_card = vec![format!("&7Lines: &f{}", lore_lines.len())];
        for line in lore_lines.iter().take(4) {
            lore_card.push(format!("&8- &r{line}"));
        }
        lore_card.push("&aLeft-Click: &fAdd line".to_owned());
        lore_card.push("&eRight-Click: &fRemove last".to_owned());
        lore_card.push("&cShift-Right: &fClear all".to_owned());

        let mut action_card = vec![format!("&7Actions: &f{}", actions.len())];
        for act in actions.iter().take(4) {
            action_card.push(format!("&8- &f{act}"));
        }
        action_card.push("&aLeft-Click: &fAdd action".to_owned());
        action_card.push("&eRight-Click: &fRemove last".to_owned());
        action_card.push("&cShift-Right: &fClear all".to_owned());

        let switch_label = self.state.app.i18n.tr(
            &self.locale,
            "editor.layer_switch",
            &[
                ("current", &layer_idx.to_string()),
                ("total", &layer_total.to_string()),
            ],
        );
        let add_layer_label = self
            .state
            .app
            .i18n
            .tr(&self.locale, "editor.layer_add", &[]);

        let mut switch_lore = vec![format!("&7Current key: &f{}", self.button_key)];
        for k in &layers {
            let p = guard
                .def
                .items
                .get(k)
                .and_then(|b| b.priority)
                .unwrap_or(0);
            let marker = if k == &self.button_key { "&a▸ " } else { "&8- " };
            switch_lore.push(format!("{marker}&f{k} &8(P: {p})"));
        }

        vec![
            (4, GuiSlot::Spec(preview)),
            (
                10,
                GuiSlot::Spec(
                    GuiItemSpec::new(mat.clone(), 1)
                        .name("&e&lMaterial")
                        .lore(vec![
                            format!("&7Current: &f{mat}"),
                            "&aLeft-Click: &fCopy item in main hand".to_owned(),
                            "&eRight-Click: &fType material ID in chat".to_owned(),
                        ]),
                ),
            ),
            (
                11,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:name_tag", 1)
                        .name("&e&lDisplay Name")
                        .lore(vec![
                            format!("&7Current: &r{name_str}"),
                            format!("&8Locale: &7{}", self.locale),
                            "&aClick to enter name in chat".to_owned(),
                        ]),
                ),
            ),
            (
                12,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:writable_book", 1)
                        .name("&e&lLore Lines")
                        .lore(lore_card),
                ),
            ),
            (
                13,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:enchanted_book", amount)
                        .name("&d&lGlint & Amount")
                        .glint(glint)
                        .lore(vec![
                            format!("&7Glint: &f{glint} &8| &7Amount: &f{amount}"),
                            "&aLeft-Click: &fToggle glint".to_owned(),
                            "&eRight-Click: &fAmount +1".to_owned(),
                            "&cShift-Right: &fReset amount to 1".to_owned(),
                        ]),
                ),
            ),
            (
                14,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:command_block", 1)
                        .name("&6&lClick Actions")
                        .lore(action_card),
                ),
            ),
            (
                15,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:clock", 1)
                        .name("&b&lCooldown & Priority")
                        .lore(vec![
                            format!("&7Cooldown: &e{cooldown_str} &8| &7Priority: &f{priority}"),
                            "&aLeft-Click: &fSet cooldown (e.g. 30s, none)".to_owned(),
                            "&eRight-Click: &fPriority -1".to_owned(),
                            "&eShift-Right: &fPriority +1".to_owned(),
                        ]),
                ),
            ),
            (
                16,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:compass", 1)
                        .name("&3&lDialog URL & Bedrock Image")
                        .lore(vec![
                            format!("&7dialog_url: &f{dialog_url}"),
                            format!("&7bedrock_image: &f{bedrock_img}"),
                            "&aLeft-Click: &fSet Dialog URL".to_owned(),
                            "&eRight-Click: &fSet Bedrock image path/URL".to_owned(),
                        ]),
                ),
            ),
            (
                18,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:repeater", layer_total.min(64) as u8)
                        .name(switch_label)
                        .glint(layer_total > 1)
                        .lore(switch_lore),
                ),
            ),
            (
                19,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:anvil", 1)
                        .name(add_layer_label)
                        .lore(vec![
                            format!("&7Adds a new priority layer on slot #{}", self.menu_slot),
                        ]),
                ),
            ),
            (
                20,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:red_concrete", 1)
                        .name("&c&lDelete Button")
                        .lore(vec!["&7Remove this button from the slot".to_owned()]),
                ),
            ),
            (
                22,
                GuiSlot::Spec(
                    GuiItemSpec::new("minecraft:arrow", 1)
                        .name("&e&l← Back to Canvas")
                        .lore(vec!["&7Return to menu editor".to_owned()]),
                ),
            ),
        ]
    }

    async fn on_click(&self, ctx: &GuiClickContext<'_>) -> ClickOutcome {
        if !ctx.is_top_inventory() {
            return ClickOutcome::Cancel;
        }
        let slot = ctx.raw_slot as u32;
        let btn_key = self.button_key.clone();
        let reopen_slot = Some((self.menu_slot, self.button_key.clone()));
        let def_loc = self.state.app.i18n.default_locale();

        match slot {
            10 => {
                if ctx.click_type == ClickType::Right {
                    ask_editor_input(
                        Arc::clone(&self.state),
                        ctx.player,
                        Arc::clone(&self.draft),
                        reopen_slot,
                        self.locale.clone(),
                        "&eEnter material ID (e.g. minecraft:emerald or diamond):",
                        move |draft, reply| {
                            if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                                btn.material = Some(normalize_item_key(&reply));
                                draft.dirty = true;
                            }
                            Ok(())
                        },
                    )
                    .await;
                    return ClickOutcome::Cancel;
                }
                if let Some(mat) = read_main_hand_material(ctx.player).await {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key) {
                        btn.material = Some(mat);
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                } else {
                    let msg = self
                        .state
                        .app
                        .i18n
                        .tr(&self.locale, "editor.hold_item_hint", &[]);
                    ctx.player
                        .send_system_message(self.state.app.prefix().legacy(&msg), false);
                    ClickOutcome::Cancel
                }
            }
            11 => {
                let loc = self.locale.clone();
                ask_editor_input(
                    Arc::clone(&self.state),
                    ctx.player,
                    Arc::clone(&self.draft),
                    reopen_slot,
                    self.locale.clone(),
                    "&eEnter button display name (supports & colors and %placeholders%):",
                    move |draft, reply| {
                        if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                            match btn.name {
                                Some(ref mut existing) => existing.set_for_locale(&loc, reply),
                                None => btn.name = Some(LocalizedString::Plain(reply)),
                            }
                            draft.dirty = true;
                        }
                        Ok(())
                    },
                )
                .await;
                ClickOutcome::Cancel
            }
            12 => match ctx.click_type {
                ClickType::Right => {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key)
                        && let Some(ref mut lore) = btn.lore
                        && lore.pop_for_locale(&self.locale, &def_loc)
                    {
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                }
                ClickType::ShiftRight => {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key) {
                        if let Some(ref mut lore) = btn.lore {
                            lore.clear_for_locale(&self.locale, &def_loc);
                        } else {
                            btn.lore = None;
                        }
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                }
                _ => {
                    let loc = self.locale.clone();
                    ask_editor_input(
                        Arc::clone(&self.state),
                        ctx.player,
                        Arc::clone(&self.draft),
                        reopen_slot,
                        self.locale.clone(),
                        "&eEnter lore line to append:",
                        move |draft, reply| {
                            if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                                match btn.lore {
                                    Some(ref mut existing) => {
                                        existing.push_for_locale(&loc, &def_loc, reply);
                                    }
                                    None => btn.lore = Some(LocalizedLore::Plain(vec![reply])),
                                }
                                draft.dirty = true;
                            }
                            Ok(())
                        },
                    )
                    .await;
                    ClickOutcome::Cancel
                }
            },
            13 => {
                let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(btn) = guard.def.items.get_mut(&btn_key) {
                    match ctx.click_type {
                        ClickType::Right => {
                            let cur = btn.amount.unwrap_or(1);
                            btn.amount = Some(if cur >= 64 { 1 } else { cur + 1 });
                        }
                        ClickType::ShiftRight => {
                            btn.amount = Some(1);
                        }
                        _ => {
                            btn.glint = Some(!btn.glint.unwrap_or(false));
                        }
                    }
                    guard.dirty = true;
                }
                ClickOutcome::CancelAndRefresh
            }
            14 => match ctx.click_type {
                ClickType::Right => {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key)
                        && let Some(ref mut acts) = btn.click_actions
                    {
                        acts.pop();
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                }
                ClickType::ShiftRight => {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key) {
                        btn.click_actions = None;
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                }
                _ => {
                    ask_editor_input(
                        Arc::clone(&self.state),
                        ctx.player,
                        Arc::clone(&self.draft),
                        reopen_slot,
                        self.locale.clone(),
                        "&6Enter action (e.g. [message] &aHi! or [open_menu] main or [close]):",
                        move |draft, reply| {
                            parse_action(&reply)?;
                            if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                                btn.click_actions.get_or_insert_with(Vec::new).push(reply);
                                draft.dirty = true;
                            }
                            Ok(())
                        },
                    )
                    .await;
                    ClickOutcome::Cancel
                }
            },
            15 => match ctx.click_type {
                ClickType::Right => {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key) {
                        btn.priority = Some(btn.priority.unwrap_or(0).saturating_sub(1));
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                }
                ClickType::ShiftRight => {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(btn) = guard.def.items.get_mut(&btn_key) {
                        btn.priority = Some(btn.priority.unwrap_or(0).saturating_add(1));
                        guard.dirty = true;
                    }
                    ClickOutcome::CancelAndRefresh
                }
                _ => {
                    ask_editor_input(
                        Arc::clone(&self.state),
                        ctx.player,
                        Arc::clone(&self.draft),
                        reopen_slot,
                        self.locale.clone(),
                        "&bEnter cooldown duration (e.g. 30s, 5m, or 'none'):",
                        move |draft, reply| {
                            let new_cd = if reply.eq_ignore_ascii_case("none")
                                || reply.eq_ignore_ascii_case("0")
                            {
                                None
                            } else {
                                let spec = DurationSpec::Text(reply);
                                spec.to_duration()?;
                                Some(spec)
                            };
                            if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                                btn.cooldown = new_cd;
                                draft.dirty = true;
                            }
                            Ok(())
                        },
                    )
                    .await;
                    ClickOutcome::Cancel
                }
            },
            16 => {
                if ctx.click_type == ClickType::Right {
                    ask_editor_input(
                        Arc::clone(&self.state),
                        ctx.player,
                        Arc::clone(&self.draft),
                        reopen_slot,
                        self.locale.clone(),
                        "&3Enter Bedrock image path/URL (e.g. textures/items/emerald or 'none'):",
                        move |draft, reply| {
                            if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                                btn.bedrock_image = if reply.eq_ignore_ascii_case("none") {
                                    None
                                } else {
                                    Some(reply)
                                };
                                draft.dirty = true;
                            }
                            Ok(())
                        },
                    )
                    .await;
                } else {
                    ask_editor_input(
                        Arc::clone(&self.state),
                        ctx.player,
                        Arc::clone(&self.draft),
                        reopen_slot,
                        self.locale.clone(),
                        "&3Enter Java Dialog URL (https://... or 'none'):",
                        move |draft, reply| {
                            let new_url = if reply.eq_ignore_ascii_case("none") {
                                None
                            } else {
                                if !is_valid_url_or_placeholder(&reply) {
                                    return Err(format!("Invalid URL '{reply}' (use https://...)"));
                                }
                                Some(reply)
                            };
                            if let Some(btn) = draft.def.items.get_mut(&btn_key) {
                                btn.dialog_url = new_url;
                                draft.dirty = true;
                            }
                            Ok(())
                        },
                    )
                    .await;
                }
                ClickOutcome::Cancel
            }
            18 => {
                let next_key = {
                    let guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    let layers = guard.find_all_button_keys_for_slot(self.menu_slot);
                    if layers.len() <= 1 {
                        None
                    } else {
                        let cur = layers
                            .iter()
                            .position(|k| k == &self.button_key)
                            .unwrap_or(0);
                        Some(layers[(cur + 1) % layers.len()].clone())
                    }
                };
                if let Some(key) = next_key {
                    ClickOutcome::reopen(SlotEditorScreen {
                        state: Arc::clone(&self.state),
                        draft: Arc::clone(&self.draft),
                        menu_slot: self.menu_slot,
                        button_key: key,
                        locale: self.locale.clone(),
                    })
                } else {
                    ClickOutcome::Cancel
                }
            }
            19 => {
                let (new_key, new_prio) = {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    let layers = guard.find_all_button_keys_for_slot(self.menu_slot);
                    let max_prio = layers
                        .iter()
                        .filter_map(|k| guard.def.items.get(k))
                        .map(|b| b.priority.unwrap_or(0))
                        .max()
                        .unwrap_or(0);
                    let prio = max_prio.saturating_add(1);
                    let key = guard.create_button_at_slot_with_priority(
                        self.menu_slot,
                        "minecraft:stone".to_owned(),
                        prio,
                    );
                    (key, prio)
                };
                let prio_s = new_prio.to_string();
                let msg = self.state.app.i18n.tr(
                    &self.locale,
                    "editor.layer_added",
                    &[("key", new_key.as_str()), ("priority", prio_s.as_str())],
                );
                ctx.player
                    .send_system_message(self.state.app.prefix().legacy(&msg), false);
                ClickOutcome::reopen(SlotEditorScreen {
                    state: Arc::clone(&self.state),
                    draft: Arc::clone(&self.draft),
                    menu_slot: self.menu_slot,
                    button_key: new_key,
                    locale: self.locale.clone(),
                })
            }
            20 => {
                {
                    let mut guard = self.draft.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.remove_button_from_slot(self.menu_slot, &self.button_key);
                }
                ClickOutcome::reopen(MenuEditorScreen {
                    state: Arc::clone(&self.state),
                    draft: Arc::clone(&self.draft),
                    locale: self.locale.clone(),
                })
            }
            22 => ClickOutcome::reopen(MenuEditorScreen {
                state: Arc::clone(&self.state),
                draft: Arc::clone(&self.draft),
                locale: self.locale.clone(),
            }),
            _ => ClickOutcome::Cancel,
        }
    }
}

async fn read_main_hand_material(player: &Player) -> Option<String> {
    let stack = player.get_inventory().get_main_hand()?;
    let snap = ItemSnapshot::from_stack(&stack).await.ok().flatten()?;
    snap.normalized_item_id()
}

#[allow(clippy::too_many_arguments)]
async fn ask_editor_input<F>(
    state: Arc<ExaMenusState>,
    player: &Player,
    draft: Arc<Mutex<EditorDraft>>,
    reopen_slot: Option<(u32, String)>,
    locale: String,
    prompt: &str,
    apply_fn: F,
) where
    F: Fn(&mut EditorDraft, String) -> Result<(), String> + Send + Sync + 'static,
{
    let Some(gui) = state.app.gui() else {
        return;
    };

    let cancel_hint = state.app.i18n.tr(&locale, "prompt.cancel_hint", &[]);
    let full_prompt = format!("{prompt} {cancel_hint}");

    let st_in = Arc::clone(&state);
    let draft_in = Arc::clone(&draft);
    let reopen_in = reopen_slot.clone();
    let loc_in = locale.clone();
    let apply_arc = Arc::new(apply_fn);

    let st_cancel = Arc::clone(&state);
    let draft_cancel = Arc::clone(&draft);
    let reopen_cancel = reopen_slot;
    let loc_cancel = locale;

    let req = PromptRequest::new(player, full_prompt, EDITOR_PROMPT_TIMEOUT_SECS, move |pctx| {
        let st = Arc::clone(&st_in);
        let d = Arc::clone(&draft_in);
        let reopen = reopen_in.clone();
        let loc = loc_in.clone();
        let apply = Arc::clone(&apply_arc);

        async move {
            let Some(p) = pctx.player() else {
                return;
            };
            let reply = pctx.message.trim().to_owned();
            let result = {
                let mut guard = d.lock().unwrap_or_else(PoisonError::into_inner);
                apply(&mut guard, reply)
            };
            if let Err(err) = result {
                p.send_system_message(st.app.prefix().legacy(&format!("&c{err}")), false);
            }
            reopen_editor_screen(&st, &pctx.server, &p, d, reopen, loc).await;
        }
    })
    .on_cancel(move |cctx| {
        let st = Arc::clone(&st_cancel);
        let d = Arc::clone(&draft_cancel);
        let reopen = reopen_cancel.clone();
        let loc = loc_cancel.clone();
        async move {
            if let Some(srv) = cctx.server
                && let Some(p) = srv.get_player_by_uuid(cctx.player_uuid.to_wit())
            {
                let key = match cctx.reason {
                    PromptCancelReason::CancelledByWord => "prompt.cancelled",
                    PromptCancelReason::Timeout => "prompt.timeout",
                    PromptCancelReason::PlayerLeft | PromptCancelReason::Replaced => return,
                };
                let msg = st.app.i18n.tr(&loc, key, &[]);
                p.send_system_message(st.app.prefix().legacy(&msg), false);
                reopen_editor_screen(&st, &srv, &p, d, reopen, loc).await;
            }
        }
    });

    gui.prompts().ask(req).await;
}

async fn reopen_editor_screen(
    state: &Arc<ExaMenusState>,
    server: &Server,
    player: &Player,
    draft: Arc<Mutex<EditorDraft>>,
    reopen_slot: Option<(u32, String)>,
    locale: String,
) {
    let Some(gui) = state.app.gui() else {
        return;
    };
    if let Some((menu_slot, button_key)) = reopen_slot {
        gui.open(
            server,
            player,
            SlotEditorScreen {
                state: Arc::clone(state),
                draft,
                menu_slot,
                button_key,
                locale,
            },
        )
        .await;
    } else {
        gui.open(
            server,
            player,
            MenuEditorScreen {
                state: Arc::clone(state),
                draft,
                locale,
            },
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_from_multi_slot_only_removes_target_slot() {
        let mut items = BTreeMap::new();
        items.insert(
            "border".to_owned(),
            ButtonDef {
                slots: vec![SlotSpec::Range("0-4".to_owned())],
                material: Some("minecraft:black_stained_glass_pane".to_owned()),
                ..ButtonDef::default()
            },
        );
        let mut draft = EditorDraft {
            menu_id: "test".to_owned(),
            source_path: "menus/test.jsonc".to_owned(),
            def: MenuFileDef {
                size: Some(MenuScreenSize::Generic9x1),
                items,
                ..MenuFileDef::default()
            },
            dirty: false,
            page: 0,
        };

        draft.remove_button_from_slot(2, "border");
        assert!(draft.dirty);
        let btn = draft.def.items.get("border").expect("button should remain");
        assert!(btn.slot.is_none());
        let expanded: Vec<u32> = btn
            .slots
            .iter()
            .flat_map(|s| s.expand().unwrap())
            .collect();
        assert_eq!(expanded, vec![0, 1, 3, 4]);
    }

    #[test]
    fn find_all_button_keys_orders_by_priority() {
        let mut items = BTreeMap::new();
        items.insert(
            "fallback".to_owned(),
            ButtonDef {
                slot: Some(4),
                priority: Some(5),
                ..ButtonDef::default()
            },
        );
        items.insert(
            "vip".to_owned(),
            ButtonDef {
                slot: Some(4),
                priority: Some(0),
                ..ButtonDef::default()
            },
        );
        let draft = EditorDraft {
            menu_id: "test".to_owned(),
            source_path: "menus/test.jsonc".to_owned(),
            def: MenuFileDef {
                size: Some(MenuScreenSize::Generic9x1),
                items,
                ..MenuFileDef::default()
            },
            dirty: false,
            page: 0,
        };
        assert_eq!(
            draft.find_all_button_keys_for_slot(4),
            vec!["vip".to_owned(), "fallback".to_owned()]
        );
    }

    #[test]
    fn by_locale_edits_preserve_other_translations() {
        let mut map = BTreeMap::new();
        map.insert("en_us".to_owned(), "Title EN".to_owned());
        map.insert("ru_ru".to_owned(), "Title RU".to_owned());
        let mut title = LocalizedString::ByLocale(map);
        title.set_for_locale("ru_ru", "Новый RU".to_owned());
        assert_eq!(title.resolve("en_us", "en_us"), "Title EN");
        assert_eq!(title.resolve("ru_ru", "en_us"), "Новый RU");
    }
}
