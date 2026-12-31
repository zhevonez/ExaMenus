use std::collections::BTreeMap;
use std::time::Duration;

use exa_core::time_fmt::parse_duration;
use pumpkin_plugin_api::Screen;
use pumpkin_plugin_api::java_dialogs::LinkType as DialogLinkType;
use pumpkin_plugin_api::player::KnownServerLink;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_default_render_mode(v: &MenuRenderMode) -> bool {
    *v == MenuRenderMode::Auto
}

fn is_default_req_mode(v: &RequirementMode) -> bool {
    *v == RequirementMode::All
}

/// Текст, который может быть задан либо одной строкой, либо словарём по локалям клиента
/// (`{ "en_us": "Main Menu", "ru_ru": "Главное меню", "default": "Main Menu" }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocalizedString {
    Plain(String),
    ByLocale(BTreeMap<String, String>),
}

impl Default for LocalizedString {
    fn default() -> Self {
        Self::Plain(String::new())
    }
}

impl LocalizedString {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Plain(s) => s.trim().is_empty(),
            Self::ByLocale(map) => map.values().all(|v| v.trim().is_empty()),
        }
    }

    /// Подбирает наиболее подходящую строку по локали игрока с fallback на `default` и `default_locale`.
    #[must_use]
    pub fn resolve<'a>(&'a self, player_locale: &str, default_locale: &str) -> &'a str {
        match self {
            Self::Plain(s) => s.as_str(),
            Self::ByLocale(map) => resolve_locale_map(map, player_locale, default_locale)
                .map_or("", String::as_str),
        }
    }

    /// Возвращает все текстовые варианты (нужно для извлечения всех `%placeholder%` на этапе компиляции).
    #[must_use]
    pub fn all_texts(&self) -> Vec<&str> {
        match self {
            Self::Plain(s) => vec![s.as_str()],
            Self::ByLocale(map) => map.values().map(String::as_str).collect(),
        }
    }

    /// Обновляет текст для указанной локали, сохраняя остальные переводы при `ByLocale`.
    pub fn set_for_locale(&mut self, locale: &str, value: String) {
        match self {
            Self::Plain(s) => *s = value,
            Self::ByLocale(map) => {
                let norm = normalize_locale_key(locale);
                let existing_key = map
                    .keys()
                    .find(|k| normalize_locale_key(k) == norm)
                    .cloned();
                let target_key = existing_key.unwrap_or_else(|| {
                    if norm.is_empty() {
                        "default".to_owned()
                    } else {
                        norm
                    }
                });
                map.insert(target_key, value);
            }
        }
    }
}

/// Список строк лора, который может быть задан массивом либо словарём по локалям клиента.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocalizedLore {
    Plain(Vec<String>),
    ByLocale(BTreeMap<String, Vec<String>>),
}

impl Default for LocalizedLore {
    fn default() -> Self {
        Self::Plain(Vec::new())
    }
}

impl LocalizedLore {
    #[must_use]
    pub fn resolve<'a>(&'a self, player_locale: &str, default_locale: &str) -> &'a [String] {
        match self {
            Self::Plain(lines) => lines.as_slice(),
            Self::ByLocale(map) => resolve_locale_map(map, player_locale, default_locale)
                .map_or(&[], Vec::as_slice),
        }
    }

    #[must_use]
    pub fn all_lines(&self) -> Vec<&str> {
        match self {
            Self::Plain(lines) => lines.iter().map(String::as_str).collect(),
            Self::ByLocale(map) => map
                .values()
                .flat_map(|v| v.iter().map(String::as_str))
                .collect(),
        }
    }

    /// Добавляет строку лора для указанной локали (сохраняя остальные локали в `ByLocale`).
    pub fn push_for_locale(&mut self, locale: &str, default_locale: &str, line: String) {
        match self {
            Self::Plain(lines) => lines.push(line),
            Self::ByLocale(map) => {
                let target_key = resolve_or_insert_locale_key(map, locale, default_locale);
                map.entry(target_key).or_default().push(line);
            }
        }
    }

    /// Удаляет последнюю строку лора для указанной локали.
    pub fn pop_for_locale(&mut self, locale: &str, default_locale: &str) -> bool {
        match self {
            Self::Plain(lines) => lines.pop().is_some(),
            Self::ByLocale(map) => {
                let target_key = resolve_or_insert_locale_key(map, locale, default_locale);
                map.get_mut(&target_key).and_then(Vec::pop).is_some()
            }
        }
    }

    /// Очищает лор для указанной локали (сохраняя остальные переводы).
    pub fn clear_for_locale(&mut self, locale: &str, default_locale: &str) {
        match self {
            Self::Plain(lines) => lines.clear(),
            Self::ByLocale(map) => {
                let target_key = resolve_or_insert_locale_key(map, locale, default_locale);
                if let Some(lines) = map.get_mut(&target_key) {
                    lines.clear();
                }
            }
        }
    }
}

fn resolve_or_insert_locale_key<V: Clone + Default>(
    map: &mut BTreeMap<String, V>,
    locale: &str,
    default_locale: &str,
) -> String {
    let norm = normalize_locale_key(locale);
    if let Some(existing) = map.keys().find(|k| normalize_locale_key(k) == norm).cloned() {
        return existing;
    }
    let fallback_val = resolve_locale_map(map, locale, default_locale)
        .cloned()
        .unwrap_or_default();
    let key = if norm.is_empty() {
        "default".to_owned()
    } else {
        norm
    };
    map.insert(key.clone(), fallback_val);
    key
}

fn resolve_locale_map<'a, V>(
    map: &'a BTreeMap<String, V>,
    player_locale: &str,
    default_locale: &str,
) -> Option<&'a V> {
    if map.is_empty() {
        return None;
    }

    let p_norm = normalize_locale_key(player_locale);
    let d_norm = normalize_locale_key(default_locale);

    // 1. Точное совпадение с локалью игрока (например, "ru_ru")
    if let Some(v) = find_locale_exact(map, &p_norm) {
        return Some(v);
    }

    // 2. Совпадение по префиксу языка игрока (например, "ru_ua" -> "ru" или "ru_ru")
    let p_lang = p_norm.split('_').next().unwrap_or("");
    if !p_lang.is_empty()
        && let Some(v) = find_locale_by_lang(map, p_lang)
    {
        return Some(v);
    }

    // 3. Явный ключ "default"
    if let Some(v) = find_locale_exact(map, "default") {
        return Some(v);
    }

    // 4. Серверная локаль по умолчанию
    if let Some(v) = find_locale_exact(map, &d_norm) {
        return Some(v);
    }
    let d_lang = d_norm.split('_').next().unwrap_or("");
    if !d_lang.is_empty()
        && let Some(v) = find_locale_by_lang(map, d_lang)
    {
        return Some(v);
    }

    // 5. Fallback на en_us / en / первую запись
    find_locale_exact(map, "en_us")
        .or_else(|| find_locale_by_lang(map, "en"))
        .or_else(|| map.values().next())
}

fn normalize_locale_key(raw: &str) -> String {
    raw.trim().replace('-', "_").to_ascii_lowercase()
}

fn find_locale_exact<'a, V>(map: &'a BTreeMap<String, V>, target_norm: &str) -> Option<&'a V> {
    if target_norm.is_empty() {
        return None;
    }
    map.iter()
        .find(|(k, _)| normalize_locale_key(k) == target_norm)
        .map(|(_, v)| v)
}

fn find_locale_by_lang<'a, V>(map: &'a BTreeMap<String, V>, lang: &str) -> Option<&'a V> {
    if let Some(exact) = find_locale_exact(map, lang) {
        return Some(exact);
    }
    let prefix = format!("{lang}_");
    map.iter()
        .find(|(k, _)| normalize_locale_key(k).starts_with(&prefix))
        .map(|(_, v)| v)
}

/// Длительность кулдауна: число секунд (`30`) или человекочитаемая строка (`"30s"`, `"5m"`, `"1h 30m"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DurationSpec {
    Seconds(u64),
    Text(String),
}

impl DurationSpec {
    pub fn to_duration(&self) -> Result<Duration, String> {
        match self {
            Self::Seconds(secs) => Ok(Duration::from_secs(*secs)),
            Self::Text(raw) => parse_duration(raw)
                .ok_or_else(|| format!("invalid duration '{raw}' (expected e.g. 30, '30s', '5m', '1h')")),
        }
    }
}

/// Описание аргумента меню для `/menu <id> [args...]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MenuArgSpec {
    Short(String),
    Detailed(MenuArgDetailed),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuArgDetailed {
    pub name: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

const fn default_true() -> bool {
    true
}

/// Режим отображения меню для разных клиентов (Java GUI / Bedrock Form / Java 1.21.6+ Dialog).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuRenderMode {
    /// Автовыбор: Java -> сундук (GUI), Bedrock -> нативная форма (если включено в config.json).
    #[default]
    Auto,
    /// Всегда классический контейнер-инвентарь (GUI).
    Inventory,
    /// Нативная Bedrock SimpleForm для Bedrock-игроков (для Java — fallback в инвентарь).
    BedrockForm,
    /// Нативный Java 1.21.6+ Dialog для Java-игроков (для Bedrock — авто-рендер в Bedrock Form).
    JavaDialog,
}

impl MenuRenderMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Inventory => "inventory",
            Self::BedrockForm => "bedrock_form",
            Self::JavaDialog => "java_dialog",
        }
    }

    #[must_use]
    pub const fn next_cycle(self) -> Self {
        match self {
            Self::Auto => Self::Inventory,
            Self::Inventory => Self::BedrockForm,
            Self::BedrockForm => Self::JavaDialog,
            Self::JavaDialog => Self::Auto,
        }
    }
}

/// Настройки авто-рендера конкретного меню в Bedrock Form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BedrockMenuConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<LocalizedString>,
    #[serde(skip_serializing_if = "is_true")]
    pub hide_decorative: bool,
}

impl Default for BedrockMenuConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            content: None,
            hide_decorative: true,
        }
    }
}

/// Тип Java 1.21.6+ диалога.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuDialogType {
    #[default]
    MultiAction,
    Notice,
    Confirmation,
    ServerLinks,
}

/// Встроенный тип серверной ссылки (Esc -> Server Links и Java Dialogs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnownLinkType {
    BugReport,
    CommunityGuidelines,
    Support,
    Status,
    Feedback,
    Community,
    Website,
    Forums,
    News,
    Announcements,
}

impl KnownLinkType {
    #[must_use]
    pub const fn to_known_server_link(self) -> KnownServerLink {
        match self {
            Self::BugReport => KnownServerLink::BugReport,
            Self::CommunityGuidelines => KnownServerLink::CommunityGuidelines,
            Self::Support => KnownServerLink::Support,
            Self::Status => KnownServerLink::Status,
            Self::Feedback => KnownServerLink::Feedback,
            Self::Community => KnownServerLink::Community,
            Self::Website => KnownServerLink::Website,
            Self::Forums => KnownServerLink::Forums,
            Self::News => KnownServerLink::News,
            Self::Announcements => KnownServerLink::Announcements,
        }
    }

    #[must_use]
    pub const fn to_dialog_link_type(self) -> DialogLinkType {
        match self {
            Self::BugReport => DialogLinkType::BugReport,
            Self::CommunityGuidelines => DialogLinkType::CommunityGuidelines,
            Self::Support => DialogLinkType::Support,
            Self::Status => DialogLinkType::Status,
            Self::Feedback => DialogLinkType::Feedback,
            Self::Community => DialogLinkType::Community,
            Self::Website => DialogLinkType::Website,
            Self::Forums => DialogLinkType::Forums,
            Self::News => DialogLinkType::News,
            Self::Announcements => DialogLinkType::Announcements,
        }
    }
}

/// Описание серверной ссылки (используется и в `config.json` Server Links, и в Java Dialogs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLinkDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known: Option<KnownLinkType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<LocalizedString>,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
}

/// Настройки рендера меню как нативного Java 1.21.6+ Dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JavaDialogConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog_type: Option<MenuDialogType>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<LocalizedString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_close_with_escape: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_title: Option<LocalizedString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button_width: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<ServerLinkDef>,
    #[serde(skip_serializing_if = "is_true")]
    pub hide_decorative: bool,
}

impl Default for JavaDialogConfig {
    fn default() -> Self {
        Self {
            dialog_type: None,
            body: Vec::new(),
            can_close_with_escape: None,
            external_title: None,
            button_width: None,
            links: Vec::new(),
            hide_decorative: true,
        }
    }
}

/// Конфигурация размера / типа контейнера меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuScreenSize {
    Generic9x1,
    Generic9x2,
    Generic9x3,
    Generic9x4,
    Generic9x5,
    Generic9x6,
    Generic3x3,
    Hopper,
    ShulkerBox,
}

impl MenuScreenSize {
    #[must_use]
    pub const fn to_screen(self) -> Screen {
        match self {
            Self::Generic9x1 => Screen::Generic9x1,
            Self::Generic9x2 => Screen::Generic9x2,
            Self::Generic9x3 => Screen::Generic9x3,
            Self::Generic9x4 => Screen::Generic9x4,
            Self::Generic9x5 => Screen::Generic9x5,
            Self::Generic9x6 => Screen::Generic9x6,
            Self::Generic3x3 => Screen::Generic3x3,
            Self::Hopper => Screen::Hopper,
            Self::ShulkerBox => Screen::ShulkerBox,
        }
    }

    #[must_use]
    pub const fn slot_count(self) -> u32 {
        match self {
            Self::Generic9x1 | Self::Generic3x3 => 9,
            Self::Generic9x2 => 18,
            Self::Generic9x3 | Self::ShulkerBox => 27,
            Self::Generic9x4 => 36,
            Self::Generic9x5 => 45,
            Self::Generic9x6 => 54,
            Self::Hopper => 5,
        }
    }

    #[must_use]
    pub const fn grid_dims(self) -> (usize, usize) {
        match self {
            Self::Generic9x1 => (9, 1),
            Self::Generic9x2 => (9, 2),
            Self::Generic9x3 | Self::ShulkerBox => (9, 3),
            Self::Generic9x4 => (9, 4),
            Self::Generic9x5 => (9, 5),
            Self::Generic9x6 => (9, 6),
            Self::Generic3x3 => (3, 3),
            Self::Hopper => (5, 1),
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Generic9x1 => "9x1",
            Self::Generic9x2 => "9x2",
            Self::Generic9x3 => "9x3",
            Self::Generic9x4 => "9x4",
            Self::Generic9x5 => "9x5",
            Self::Generic9x6 => "9x6",
            Self::Generic3x3 => "3x3",
            Self::Hopper => "hopper",
            Self::ShulkerBox => "shulker",
        }
    }

    #[must_use]
    pub const fn next_cycle(self) -> Self {
        match self {
            Self::Generic9x1 => Self::Generic9x2,
            Self::Generic9x2 => Self::Generic9x3,
            Self::Generic9x3 => Self::Generic9x4,
            Self::Generic9x4 => Self::Generic9x5,
            Self::Generic9x5 => Self::Generic9x6,
            Self::Generic9x6 => Self::Hopper,
            Self::Hopper => Self::Generic3x3,
            Self::Generic3x3 => Self::ShulkerBox,
            Self::ShulkerBox => Self::Generic9x1,
        }
    }

    #[must_use]
    pub const fn from_rows(rows: usize) -> Option<Self> {
        match rows {
            1 => Some(Self::Generic9x1),
            2 => Some(Self::Generic9x2),
            3 => Some(Self::Generic9x3),
            4 => Some(Self::Generic9x4),
            5 => Some(Self::Generic9x5),
            6 => Some(Self::Generic9x6),
            _ => None,
        }
    }

    #[must_use]
    pub fn from_number(n: u64) -> Option<Self> {
        match n {
            1 | 9 => Some(Self::Generic9x1),
            2 | 18 => Some(Self::Generic9x2),
            3 | 27 => Some(Self::Generic9x3),
            4 | 36 => Some(Self::Generic9x4),
            5 | 45 => Some(Self::Generic9x5),
            6 | 54 => Some(Self::Generic9x6),
            _ => None,
        }
    }

    #[must_use]
    pub fn parse_str(s: &str) -> Option<Self> {
        let lower = s.trim().to_ascii_lowercase();
        match lower.as_str() {
            "9x1" | "1" | "9" => Some(Self::Generic9x1),
            "9x2" | "2" | "18" => Some(Self::Generic9x2),
            "9x3" | "3" | "27" | "chest" => Some(Self::Generic9x3),
            "9x4" | "4" | "36" => Some(Self::Generic9x4),
            "9x5" | "5" | "45" => Some(Self::Generic9x5),
            "9x6" | "6" | "54" | "double_chest" | "large_chest" => Some(Self::Generic9x6),
            "3x3" | "dispenser" | "dropper" => Some(Self::Generic3x3),
            "hopper" | "5x1" => Some(Self::Hopper),
            "shulker" | "shulker_box" => Some(Self::ShulkerBox),
            _ => None,
        }
    }
}

impl Serialize for MenuScreenSize {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.label())
    }
}

impl<'de> Deserialize<'de> for MenuScreenSize {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SizeVisitor;

        impl de::Visitor<'_> for SizeVisitor {
            type Value = MenuScreenSize;

            fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str("menu size such as 1..=6, 9..=54, '9x3', 'hopper', or '3x3'")
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                MenuScreenSize::from_number(v)
                    .ok_or_else(|| E::custom(format!("invalid menu size number '{v}'")))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if v < 0 {
                    return Err(E::custom(format!("menu size cannot be negative: {v}")));
                }
                self.visit_u64(v as u64)
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                MenuScreenSize::parse_str(v)
                    .ok_or_else(|| E::custom(format!("unknown menu size '{v}'")))
            }
        }

        deserializer.deserialize_any(SizeVisitor)
    }
}

/// Строка либо список строк (например, `"open_command": "shop"` или `["shop", "store"]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrList {
    #[default]
    Empty,
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(s) => s.trim().is_empty(),
            Self::Many(list) => list.iter().all(|s| s.trim().is_empty()),
        }
    }

    #[must_use]
    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::Empty => Vec::new(),
            Self::One(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Vec::new()
                } else {
                    vec![trimmed.to_owned()]
                }
            }
            Self::Many(list) => list
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }

    #[must_use]
    pub fn from_vec(mut cmds: Vec<String>) -> Self {
        cmds.retain(|s| !s.trim().is_empty());
        match cmds.len() {
            0 => Self::Empty,
            1 => Self::One(cmds.remove(0)),
            _ => Self::Many(cmds),
        }
    }
}

/// Один слот либо строка диапазона/списка (`0`, `"0-8"`, `"0..=8"`, `"10,12,14"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SlotSpec {
    Single(u32),
    Range(String),
}

impl SlotSpec {
    /// Разворачивает спецификацию слота(ов) в список индексов.
    pub fn expand(&self) -> Result<Vec<u32>, String> {
        match self {
            Self::Single(n) => Ok(vec![*n]),
            Self::Range(raw) => parse_slot_expression(raw),
        }
    }
}

/// Парсит строковое выражение слотов: `"0-8"`, `"0..=8"`, `"10,12,14"`, `"0-8,18-26"`.
pub fn parse_slot_expression(raw: &str) -> Result<Vec<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty slot expression".to_owned());
    }

    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = token.split_once("..=").or_else(|| token.split_once('-')) {
            let start: u32 = start_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid slot range start in '{token}'"))?;
            let end: u32 = end_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid slot range end in '{token}'"))?;
            if end < start {
                return Err(format!("slot range end < start in '{token}'"));
            }
            if end - start > 128 {
                return Err(format!("slot range too large in '{token}'"));
            }
            out.extend(start..=end);
        } else {
            let single: u32 = token
                .parse()
                .map_err(|_| format!("invalid slot index '{token}'"))?;
            out.push(single);
        }
    }
    Ok(out)
}

/// Один кадр анимации кнопки (переопределяет только указанные визуальные поля).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ButtonFrameDef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub material: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<LocalizedString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lore: Option<LocalizedLore>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_model_data: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skull_texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skull_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dyed_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_tooltip: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_attributes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unbreakable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enchantments: Option<BTreeMap<String, i32>>,
}

/// Файл глобальных шаблонов кнопок (`templates.jsonc`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TemplatesFile {
    pub templates: BTreeMap<String, ButtonDef>,
}

/// Источник элементов для автоматической пагинации меню.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaginationSource {
    /// Статический список записей `items` из JSONC-файла меню.
    #[default]
    List,
    /// Динамический список всех онлайн-игроков сервера.
    OnlinePlayers,
}

/// Конфигурация автоматической пагинации (`[next_page]` / `[prev_page]`, `%page%`, `%max_page%`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PaginationConfig {
    /// Слоты для заполнения элементами текущей страницы (например `["10-16", "19-25"]`).
    pub content_slots: Vec<SlotSpec>,
    /// Источник данных (`list` или `online_players`).
    pub source: PaginationSource,
    /// Записи для `source: "list"`: пары `ключ -> значение`, доступные как `%item_<ключ>%`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<BTreeMap<String, String>>,
    /// Шаблон кнопки для каждого видимого элемента страницы.
    pub item_template: ButtonDef,
    /// Опциональный декоративный предмет для пустых слотов пагинации.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_slot: Option<ButtonDef>,
}

/// Декларативное описание меню в файле `menus/**/*.jsonc`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuFileDef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub title: LocalizedString,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<MenuScreenSize>,
    #[serde(skip_serializing_if = "is_default_render_mode")]
    pub render_mode: MenuRenderMode,
    #[serde(skip_serializing_if = "StringOrList::is_empty")]
    pub open_command: StringOrList,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_permission: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_item: Option<ButtonDef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub click_cooldown_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_interval_ticks: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<MenuArgSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args_usage: Option<LocalizedString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bedrock: Option<BedrockMenuConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<JavaDialogConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pagination: Option<PaginationConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub layout: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_requirement: Option<RequirementBlock>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub open_actions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub close_actions: Vec<String>,
    pub items: BTreeMap<String, ButtonDef>,
}

/// Декларативное описание кнопки или шаблона кнопки.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ButtonDef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<SlotSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout_char: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub material: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<LocalizedString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lore: Option<LocalizedLore>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_model_data: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skull_texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skull_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dyed_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_tooltip: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_attributes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unbreakable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enchantments: Option<BTreeMap<String, i32>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub bedrock_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bedrock_hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog_hidden: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<Vec<ButtonFrameDef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_interval_ticks: Option<u64>,

    #[serde(alias = "cooldown_secs", skip_serializing_if = "Option::is_none")]
    pub cooldown: Option<DurationSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_bypass_permission: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_message: Option<LocalizedString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_actions: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_requirement: Option<RequirementBlock>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub click_requirement: Option<RequirementBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_click_requirement: Option<RequirementBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_click_requirement: Option<RequirementBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_left_click_requirement: Option<RequirementBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_right_click_requirement: Option<RequirementBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub middle_click_requirement: Option<RequirementBlock>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub click_actions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_click_actions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_click_actions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_left_click_actions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_right_click_actions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub middle_click_actions: Option<Vec<String>>,
}

impl ButtonDef {
    /// Накладывает поля `self` поверх базового шаблона `base` (явные поля в `self` имеют приоритет).
    #[must_use]
    pub fn merge_over(&self, base: &Self) -> Self {
        Self {
            template: self.template.clone(),
            slot: self.slot.or(base.slot),
            slots: if self.slots.is_empty() {
                base.slots.clone()
            } else {
                self.slots.clone()
            },
            layout_char: self.layout_char.clone().or_else(|| base.layout_char.clone()),
            priority: self.priority.or(base.priority),
            material: self.material.clone().or_else(|| base.material.clone()),
            amount: self.amount.or(base.amount),
            name: self.name.clone().or_else(|| base.name.clone()),
            lore: self.lore.clone().or_else(|| base.lore.clone()),
            glint: self.glint.or(base.glint),
            italic: self.italic.or(base.italic),
            custom_model_data: self.custom_model_data.or(base.custom_model_data),
            item_model: self.item_model.clone().or_else(|| base.item_model.clone()),
            skull_texture: self
                .skull_texture
                .clone()
                .or_else(|| base.skull_texture.clone()),
            skull_owner: self.skull_owner.clone().or_else(|| base.skull_owner.clone()),
            dyed_color: self.dyed_color.clone().or_else(|| base.dyed_color.clone()),
            hide_tooltip: self.hide_tooltip.or(base.hide_tooltip),
            hide_attributes: self.hide_attributes.or(base.hide_attributes),
            unbreakable: self.unbreakable.or(base.unbreakable),
            enchantments: self
                .enchantments
                .clone()
                .or_else(|| base.enchantments.clone()),
            bedrock_image: self
                .bedrock_image
                .clone()
                .or_else(|| base.bedrock_image.clone()),
            bedrock_hidden: self.bedrock_hidden.or(base.bedrock_hidden),
            dialog_url: self.dialog_url.clone().or_else(|| base.dialog_url.clone()),
            dialog_width: self.dialog_width.or(base.dialog_width),
            dialog_hidden: self.dialog_hidden.or(base.dialog_hidden),
            frames: self.frames.clone().or_else(|| base.frames.clone()),
            frame_interval_ticks: self.frame_interval_ticks.or(base.frame_interval_ticks),
            cooldown: self.cooldown.clone().or_else(|| base.cooldown.clone()),
            cooldown_group: self
                .cooldown_group
                .clone()
                .or_else(|| base.cooldown_group.clone()),
            cooldown_bypass_permission: self
                .cooldown_bypass_permission
                .clone()
                .or_else(|| base.cooldown_bypass_permission.clone()),
            cooldown_message: self
                .cooldown_message
                .clone()
                .or_else(|| base.cooldown_message.clone()),
            cooldown_actions: self
                .cooldown_actions
                .clone()
                .or_else(|| base.cooldown_actions.clone()),
            view_requirement: self
                .view_requirement
                .clone()
                .or_else(|| base.view_requirement.clone()),
            click_requirement: self
                .click_requirement
                .clone()
                .or_else(|| base.click_requirement.clone()),
            left_click_requirement: self
                .left_click_requirement
                .clone()
                .or_else(|| base.left_click_requirement.clone()),
            right_click_requirement: self
                .right_click_requirement
                .clone()
                .or_else(|| base.right_click_requirement.clone()),
            shift_left_click_requirement: self
                .shift_left_click_requirement
                .clone()
                .or_else(|| base.shift_left_click_requirement.clone()),
            shift_right_click_requirement: self
                .shift_right_click_requirement
                .clone()
                .or_else(|| base.shift_right_click_requirement.clone()),
            middle_click_requirement: self
                .middle_click_requirement
                .clone()
                .or_else(|| base.middle_click_requirement.clone()),
            click_actions: self
                .click_actions
                .clone()
                .or_else(|| base.click_actions.clone()),
            left_click_actions: self
                .left_click_actions
                .clone()
                .or_else(|| base.left_click_actions.clone()),
            right_click_actions: self
                .right_click_actions
                .clone()
                .or_else(|| base.right_click_actions.clone()),
            shift_left_click_actions: self
                .shift_left_click_actions
                .clone()
                .or_else(|| base.shift_left_click_actions.clone()),
            shift_right_click_actions: self
                .shift_right_click_actions
                .clone()
                .or_else(|| base.shift_right_click_actions.clone()),
            middle_click_actions: self
                .middle_click_actions
                .clone()
                .or_else(|| base.middle_click_actions.clone()),
        }
    }
}

/// Логический режим объединения условий в блоке.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementMode {
    #[default]
    All,
    Any,
}

/// Блок условий (`open_requirement`, `view_requirement`, `click_requirement` и т.д.).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RequirementBlock {
    #[serde(skip_serializing_if = "is_default_req_mode")]
    pub mode: RequirementMode,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<RequirementDef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_actions: Vec<String>,
}

/// Одно условие с поддержкой инверсии (`"invert": true`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequirementDef {
    #[serde(default, skip_serializing_if = "is_false")]
    pub invert: bool,
    #[serde(flatten)]
    pub kind: RequirementKind,
}

/// Числовой оператор сравнения для условия `compare`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareOp {
    #[serde(rename = "==", alias = "eq")]
    Eq,
    #[serde(rename = "!=", alias = "ne")]
    Ne,
    #[serde(rename = ">", alias = "gt")]
    Gt,
    #[serde(rename = ">=", alias = "ge", alias = "gte")]
    Ge,
    #[serde(rename = "<", alias = "lt")]
    Lt,
    #[serde(rename = "<=", alias = "le", alias = "lte")]
    Le,
}

/// Типы поддерживаемых условий.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequirementKind {
    HasPermission {
        permission: String,
    },
    HasMoney {
        amount: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        currency: Option<String>,
    },
    HasItem {
        material: String,
        #[serde(default = "default_item_amount")]
        amount: u32,
    },
    HasExp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        levels: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        points: Option<i32>,
    },
    HasAdvancement {
        advancement: String,
    },
    OnCooldown {
        key: String,
    },
    StringEquals {
        input: String,
        output: String,
    },
    StringEqualsIgnoreCase {
        input: String,
        output: String,
    },
    StringContains {
        input: String,
        output: String,
    },
    Compare {
        left: String,
        op: CompareOp,
        right: String,
    },
}

const fn default_item_amount() -> u32 {
    1
}

/// Проверяет, что строка является корректным HTTP(S) URL (либо содержит плейсхолдер).
#[must_use]
pub fn is_valid_url_or_placeholder(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('%') {
        return true;
    }
    trimmed.starts_with("https://") || trimmed.starts_with("http://")
}

#[cfg(test)]
mod tests {
    use exa_core::config::parse_jsonc;

    use super::*;
    use crate::config::{
        DEFAULT_INFO_DIALOG_MENU_JSONC, DEFAULT_MAIN_MENU_JSONC, DEFAULT_SHOP_HUB_MENU_JSONC,
        DEFAULT_TEMPLATES_JSONC,
    };

    #[test]
    fn parse_default_jsonc_files_succeeds() {
        let templates: TemplatesFile =
            parse_jsonc(DEFAULT_TEMPLATES_JSONC).expect("default templates jsonc should parse");
        assert!(templates.templates.contains_key("border_dark"));
        assert!(templates.templates.contains_key("close_button"));

        let main_menu: MenuFileDef =
            parse_jsonc(DEFAULT_MAIN_MENU_JSONC).expect("default main menu jsonc should parse");
        assert_eq!(main_menu.layout.len(), 3);
        assert_eq!(
            main_menu.open_command.clone().into_vec(),
            vec!["hub".to_owned(), "servermenu".to_owned()]
        );

        let shop_menu: MenuFileDef =
            parse_jsonc(DEFAULT_SHOP_HUB_MENU_JSONC).expect("default shop menu jsonc should parse");
        assert_eq!(shop_menu.size, Some(MenuScreenSize::Generic9x3));

        let info_dialog: MenuFileDef = parse_jsonc(DEFAULT_INFO_DIALOG_MENU_JSONC)
            .expect("default info_dialog menu jsonc should parse");
        assert_eq!(info_dialog.render_mode, MenuRenderMode::JavaDialog);

        // Проверка round-trip сериализации (нужно для /em edit)
        let encoded = serde_json::to_string_pretty(&main_menu).expect("menu should serialize");
        let reparsed: MenuFileDef =
            serde_json::from_str(&encoded).expect("serialized menu should reparse");
        assert_eq!(reparsed.layout, main_menu.layout);
    }

    #[test]
    fn localized_string_resolves_with_language_prefix_and_fallback() {
        let raw = r#"{ "en_us": "Shop", "ru_ru": "Магазин", "default": "Fallback" }"#;
        let loc: LocalizedString = parse_jsonc(raw).unwrap();
        assert_eq!(loc.resolve("ru_ru", "en_us"), "Магазин");
        assert_eq!(loc.resolve("ru_UA", "en_us"), "Магазин");
        assert_eq!(loc.resolve("en_gb", "ru_ru"), "Shop");
        assert_eq!(loc.resolve("fr_fr", "en_us"), "Fallback");
    }

    #[test]
    fn duration_spec_parses_seconds_and_human_text() {
        let a: DurationSpec = serde_json::from_str("45").unwrap();
        let b: DurationSpec = serde_json::from_str("\"2m 30s\"").unwrap();
        assert_eq!(a.to_duration().unwrap(), Duration::from_secs(45));
        assert_eq!(b.to_duration().unwrap(), Duration::from_secs(150));
    }

    #[test]
    fn slot_expression_parses_ranges_and_lists() {
        assert_eq!(parse_slot_expression("0-3").unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(
            parse_slot_expression("0..=2, 10, 12-13").unwrap(),
            vec![0, 1, 2, 10, 12, 13]
        );
        assert!(parse_slot_expression("5-2").is_err());
        assert!(parse_slot_expression("abc").is_err());
    }

    #[test]
    fn menu_size_deserializes_numbers_and_strings() {
        let a: MenuScreenSize = serde_json::from_str("3").unwrap();
        let b: MenuScreenSize = serde_json::from_str("27").unwrap();
        let c: MenuScreenSize = serde_json::from_str("\"9x3\"").unwrap();
        let d: MenuScreenSize = serde_json::from_str("\"hopper\"").unwrap();
        assert_eq!(a, MenuScreenSize::Generic9x3);
        assert_eq!(b, MenuScreenSize::Generic9x3);
        assert_eq!(c, MenuScreenSize::Generic9x3);
        assert_eq!(d, MenuScreenSize::Hopper);
    }

    #[test]
    fn requirements_deserialize_with_invert_and_cooldown() {
        let raw = r#"{
            "mode": "any",
            "requirements": [
                { "type": "has_permission", "permission": "vip.use", "invert": true },
                { "type": "has_money", "amount": "25.50", "currency": "gems" },
                { "type": "has_item", "material": "minecraft:diamond", "amount": 5 },
                { "type": "has_exp", "levels": 10 },
                { "type": "has_advancement", "advancement": "minecraft:story/mine_diamond" },
                { "type": "on_cooldown", "key": "daily_bonus", "invert": true },
                { "type": "string_equals", "input": "%player_world%", "output": "world" },
                { "type": "string_equals_ignore_case", "input": "%player_name%", "output": "admin" },
                { "type": "string_contains", "input": "%player_world%", "output": "nether" },
                { "type": "compare", "left": "%player_level%", "op": ">=", "right": "10" }
            ],
            "deny_actions": ["[message] &cDenied"]
        }"#;
        let block: RequirementBlock = parse_jsonc(raw).expect("requirements should parse");
        assert_eq!(block.mode, RequirementMode::Any);
        assert_eq!(block.requirements.len(), 10);
        assert!(block.requirements[0].invert);
        assert!(!block.requirements[1].invert);
    }
}
