use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use exa_core::app::ExaApp;
use exa_core::ipc_bus::IpcErrorCode;
use exa_core::item_snapshot::{ItemSnapshot, normalize_item_key, short_item_key};
use exa_core::money::Money;
use exa_core::placeholders::PlaceholderSnapshot;
use exa_core::text::legacy;
use exa_core::uuid::ExaUuid;
use pumpkin_plugin_api::host::sounds::SoundCategory;
use pumpkin_plugin_api::player::Player;
use pumpkin_plugin_api::{ItemStack, ItemStackExt, Server};

use crate::config::{EconomyIntegrationConfig, ExaMenusConfig};
use crate::eco_ipc::{eco_deliver_item, eco_deposit, eco_withdraw, parse_money_amount};
use crate::menu_gui::build_button_item_spec;
use crate::registry::MenuRegistry;

const DEFAULT_PROMPT_TIMEOUT_SECS: u64 = 30;
pub const TEMPLATE_ITEM_PREFIX: &str = "@template:";

/// Тип валидации ввода для действия `[prompt]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PromptType {
    /// Произвольный непустой текст (по умолчанию).
    #[default]
    Text,
    /// Одно слово без пробелов.
    Word,
    /// Целое число (`i64`).
    Int,
    /// Десятичное число (`f64`, конечное).
    Number,
    /// Имя онлайн-игрока на сервере.
    OnlinePlayer,
}

impl PromptType {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" | "string" | "any" => Some(Self::Text),
            "word" | "token" => Some(Self::Word),
            "int" | "integer" => Some(Self::Int),
            "number" | "num" | "float" | "decimal" => Some(Self::Number),
            "online_player" | "player" => Some(Self::OnlinePlayer),
            _ => None,
        }
    }
}

/// Арифметический оператор для `[math_var]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// Разобранное действие кнопки / меню.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedAction {
    OpenMenu {
        menu_id: String,
        args: Vec<String>,
    },
    Back,
    NextPage,
    PrevPage,
    Close,
    Refresh,
    SetVar {
        name: String,
        value: String,
    },
    MathVar {
        name: String,
        op: MathOp,
        delta: f64,
        min: Option<f64>,
        max: Option<f64>,
    },
    Message(String),
    Broadcast(String),
    Sound {
        sound_id: String,
        volume: f32,
        pitch: f32,
    },
    Title {
        title: String,
        subtitle: Option<String>,
        fade_in: i32,
        stay: i32,
        fade_out: i32,
    },
    ActionBar(String),
    PlayerCommand(String),
    Chat(String),
    ConsoleCommand(String),
    GiveItem {
        material: String,
        amount: u32,
    },
    DeliverItem {
        material: String,
        amount: u32,
        note: String,
    },
    TakeItem {
        material: String,
        amount: u32,
    },
    GiveExp {
        amount: i32,
        is_levels: bool,
    },
    TakeExp {
        amount: i32,
        is_levels: bool,
    },
    TakeMoney {
        amount: String,
        currency: Option<String>,
    },
    GiveMoney {
        amount: String,
        currency: Option<String>,
    },
    Connect {
        host: String,
        port: u16,
    },
    OpenEnderChest,
    Delay {
        ticks: u64,
    },
    Prompt {
        timeout_secs: u64,
        var_name: Option<String>,
        prompt_type: PromptType,
        prompt_text: String,
    },
    Confirm {
        title: Option<String>,
        message: String,
    },
}

impl ParsedAction {
    /// Возвращает `true`, если действие завершает текущую цепочку (последующие действия недостижимы).
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Close
                | Self::OpenMenu { .. }
                | Self::Back
                | Self::NextPage
                | Self::PrevPage
                | Self::OpenEnderChest
                | Self::Connect { .. }
        )
    }
}

/// Итог выполнения цепочки действий.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    Continue,
    Refresh,
    Close,
    Back,
    NextPage,
    PrevPage,
    OpenMenu {
        menu_id: String,
        args: Vec<String>,
    },
    OpenEnderChest,
    Delay {
        ticks: u64,
        remaining: Vec<String>,
        refresh_before_delay: bool,
    },
    Prompt {
        timeout_secs: u64,
        var_name: Option<String>,
        prompt_type: PromptType,
        prompt_text: String,
        remaining: Vec<String>,
    },
    Confirm {
        title: Option<String>,
        message: String,
        remaining: Vec<String>,
    },
    Aborted,
}

/// Контекст выполнения действий.
pub struct ActionExecContext<'a> {
    pub app: &'a Arc<ExaApp<ExaMenusConfig>>,
    pub cfg: &'a ExaMenusConfig,
    pub registry: &'a MenuRegistry,
    pub server: &'a Server,
    pub player: &'a Player,
    pub player_uuid: ExaUuid,
    pub snapshot: &'a PlaceholderSnapshot,
    pub locals: Option<&'a RwLock<HashMap<String, String>>>,
    pub menu_id: &'a str,
    pub button_id: Option<&'a str>,
    pub click_seq: u64,
}

enum RollbackOp {
    EcoWithdraw {
        money: Money,
        currency: Option<String>,
        reason: String,
        idem_key: String,
    },
    TakeItem {
        key: String,
        amount: u32,
    },
    TakeExp {
        amount: i32,
        is_levels: bool,
    },
}

/// Валидирует пользовательский ввод для `[prompt]` согласно `PromptType`.
pub fn validate_prompt_input(
    input: &str,
    prompt_type: PromptType,
    server: &Server,
) -> Result<String, &'static str> {
    let trimmed = input.trim();
    match prompt_type {
        PromptType::Text => {
            if trimmed.is_empty() {
                Err("prompt.invalid_text")
            } else {
                Ok(trimmed.to_owned())
            }
        }
        PromptType::Word => {
            if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
                Err("prompt.invalid_word")
            } else {
                Ok(trimmed.to_owned())
            }
        }
        PromptType::Int => {
            let parsed = trimmed
                .parse::<i64>()
                .map_err(|_| "prompt.invalid_int")?;
            Ok(parsed.to_string())
        }
        PromptType::Number => {
            let normalized = trimmed.replace(',', ".");
            let parsed = normalized
                .parse::<f64>()
                .map_err(|_| "prompt.invalid_number")?;
            if !parsed.is_finite() {
                return Err("prompt.invalid_number");
            }
            Ok(format_math_number(parsed))
        }
        PromptType::OnlinePlayer => {
            if let Some(target) = server.get_player_by_name(trimmed) {
                Ok(target.get_name())
            } else {
                // Case-insensitive поиск среди онлайн-игроков
                let lower = trimmed.to_ascii_lowercase();
                for online in server.get_all_players() {
                    let name = online.get_name();
                    if name.to_ascii_lowercase() == lower {
                        return Ok(name);
                    }
                }
                Err("prompt.invalid_player")
            }
        }
    }
}

/// Разбирает строку действия формата `[tag] payload`.
pub fn parse_action(raw: &str) -> Result<ParsedAction, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') {
        return Err(format!("action must start with '[tag]': '{trimmed}'"));
    }
    let Some(close_idx) = trimmed.find(']') else {
        return Err(format!("unclosed '[' in action: '{trimmed}'"));
    };

    let raw_tag = trimmed[1..close_idx].trim();
    let tag = raw_tag.to_ascii_lowercase();
    let payload = trimmed[close_idx + 1..].trim();

    if tag == "prompt" || tag.starts_with("prompt:") {
        return parse_prompt_action(&tag, payload);
    }
    if tag == "confirm" || tag.starts_with("confirm:") {
        return parse_confirm_action(raw_tag, payload);
    }

    match tag.as_str() {
        "open_menu" | "openguimenu" | "menu" => {
            let mut parts = payload.split_whitespace();
            let Some(menu_id) = parts.next() else {
                return Err("[open_menu] requires a target menu id".to_owned());
            };
            let args: Vec<String> = parts.map(str::to_owned).collect();
            Ok(ParsedAction::OpenMenu {
                menu_id: menu_id.to_owned(),
                args,
            })
        }
        "back" => Ok(ParsedAction::Back),
        "next_page" | "nextpage" => Ok(ParsedAction::NextPage),
        "prev_page" | "prevpage" => Ok(ParsedAction::PrevPage),
        "close" => Ok(ParsedAction::Close),
        "refresh" => Ok(ParsedAction::Refresh),
        "set_var" | "setvar" => parse_set_var_action(payload),
        "math_var" | "mathvar" => parse_math_var_action(payload),
        "message" | "msg" => Ok(ParsedAction::Message(payload.to_owned())),
        "broadcast" | "bc" => {
            if payload.is_empty() {
                return Err("[broadcast] requires message text".to_owned());
            }
            Ok(ParsedAction::Broadcast(payload.to_owned()))
        }
        "sound" | "playsound" => parse_sound_action(payload),
        "title" => parse_title_action(payload),
        "actionbar" | "action_bar" => Ok(ParsedAction::ActionBar(payload.to_owned())),
        "player" | "player_command" => {
            if payload.is_empty() {
                return Err("[player] requires a command".to_owned());
            }
            Ok(ParsedAction::PlayerCommand(
                payload.trim_start_matches('/').to_owned(),
            ))
        }
        "chat" => {
            if payload.is_empty() {
                return Err("[chat] requires message text".to_owned());
            }
            Ok(ParsedAction::Chat(payload.to_owned()))
        }
        "console" | "console_command" => {
            if payload.is_empty() {
                return Err("[console] requires a command".to_owned());
            }
            Ok(ParsedAction::ConsoleCommand(
                payload.trim_start_matches('/').to_owned(),
            ))
        }
        "give_item" | "giveitem" => {
            let (material, amount) = parse_item_and_amount(payload, "[give_item]")?;
            Ok(ParsedAction::GiveItem { material, amount })
        }
        "deliver_item" | "deliveritem" => parse_deliver_item(payload),
        "take_item" | "takeitem" => {
            let (material, amount) = parse_item_and_amount(payload, "[take_item]")?;
            Ok(ParsedAction::TakeItem { material, amount })
        }
        "give_exp" | "giveexp" => {
            let (amount, is_levels) = parse_exp_amount(payload, "[give_exp]")?;
            Ok(ParsedAction::GiveExp { amount, is_levels })
        }
        "take_exp" | "takeexp" => {
            let (amount, is_levels) = parse_exp_amount(payload, "[take_exp]")?;
            Ok(ParsedAction::TakeExp { amount, is_levels })
        }
        "take_money" | "takemoney" => {
            let (amount, currency) = parse_money_args(payload, "[take_money]")?;
            Ok(ParsedAction::TakeMoney { amount, currency })
        }
        "give_money" | "givemoney" => {
            let (amount, currency) = parse_money_args(payload, "[give_money]")?;
            Ok(ParsedAction::GiveMoney { amount, currency })
        }
        "connect" | "transfer" => parse_connect_action(payload),
        "open_enderchest" | "enderchest" => Ok(ParsedAction::OpenEnderChest),
        "delay" => {
            let ticks: u64 = payload
                .parse()
                .map_err(|_| format!("[delay] expects positive tick count, got '{payload}'"))?;
            if ticks == 0 {
                return Err("[delay] ticks must be >= 1".to_owned());
            }
            Ok(ParsedAction::Delay { ticks })
        }
        _ => Err(format!("unknown action tag '[{tag}]'")),
    }
}

fn parse_confirm_action(raw_tag: &str, payload: &str) -> Result<ParsedAction, String> {
    if payload.is_empty() {
        return Err("[confirm] requires confirmation message text".to_owned());
    }
    let title = raw_tag
        .split_once(':')
        .map(|(_, t)| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    Ok(ParsedAction::Confirm {
        title,
        message: payload.to_owned(),
    })
}

fn parse_set_var_action(payload: &str) -> Result<ParsedAction, String> {
    let mut parts = payload.splitn(2, char::is_whitespace);
    let Some(raw_name) = parts.next().filter(|s| !s.is_empty()) else {
        return Err("[set_var] requires '<name> <value>'".to_owned());
    };
    let name = validate_var_name(raw_name, "[set_var]")?;
    let value = parts.next().map(str::trim).unwrap_or("").to_owned();
    Ok(ParsedAction::SetVar { name, value })
}

fn parse_math_var_action(payload: &str) -> Result<ParsedAction, String> {
    let parts: Vec<&str> = payload.split_whitespace().collect();
    if parts.len() < 3 {
        return Err("[math_var] requires '<name> <+|-|*|/> <delta> [min] [max]'".to_owned());
    }
    let name = validate_var_name(parts[0], "[math_var]")?;
    let op = match parts[1] {
        "+" | "add" => MathOp::Add,
        "-" | "sub" => MathOp::Sub,
        "*" | "mul" => MathOp::Mul,
        "/" | "div" => MathOp::Div,
        other => return Err(format!("[math_var] invalid operator '{other}' (use +, -, *, /)")),
    };
    let delta: f64 = parts[2]
        .parse()
        .map_err(|_| format!("[math_var] invalid delta '{}'", parts[2]))?;
    if !delta.is_finite() {
        return Err("[math_var] delta must be finite".to_owned());
    }
    let min = match parts.get(3) {
        Some(raw) if *raw != "_" && *raw != "-" => {
            let v: f64 = raw
                .parse()
                .map_err(|_| format!("[math_var] invalid min '{raw}'"))?;
            if !v.is_finite() {
                return Err("[math_var] min must be finite".to_owned());
            }
            Some(v)
        }
        _ => None,
    };
    let max = match parts.get(4) {
        Some(raw) if *raw != "_" && *raw != "-" => {
            let v: f64 = raw
                .parse()
                .map_err(|_| format!("[math_var] invalid max '{raw}'"))?;
            if !v.is_finite() {
                return Err("[math_var] max must be finite".to_owned());
            }
            Some(v)
        }
        _ => None,
    };
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        return Err("[math_var] min cannot be greater than max".to_owned());
    }
    Ok(ParsedAction::MathVar {
        name,
        op,
        delta,
        min,
        max,
    })
}

fn parse_prompt_action(tag: &str, payload: &str) -> Result<ParsedAction, String> {
    if payload.is_empty() {
        return Err("[prompt] requires prompt text".to_owned());
    }

    let mut timeout_secs = DEFAULT_PROMPT_TIMEOUT_SECS;
    let mut var_name: Option<String> = None;
    let mut prompt_type = PromptType::Text;

    if let Some(params) = tag.strip_prefix("prompt:") {
        let tokens: Vec<&str> = params.split(':').filter(|s| !s.is_empty()).collect();
        match tokens.as_slice() {
            [] => {}
            [a] => {
                if let Ok(secs) = a.parse::<u64>() {
                    if secs == 0 {
                        return Err("[prompt] timeout seconds must be >= 1".to_owned());
                    }
                    timeout_secs = secs;
                } else if let Some(pt) = PromptType::parse(a) {
                    prompt_type = pt;
                } else {
                    var_name = Some(validate_var_name(a, "[prompt]")?);
                }
            }
            [a, b] => {
                if let Ok(secs) = a.parse::<u64>() {
                    if secs == 0 {
                        return Err("[prompt] timeout seconds must be >= 1".to_owned());
                    }
                    timeout_secs = secs;
                    if let Some(pt) = PromptType::parse(b) {
                        prompt_type = pt;
                    } else {
                        var_name = Some(validate_var_name(b, "[prompt]")?);
                    }
                } else {
                    var_name = Some(validate_var_name(a, "[prompt]")?);
                    if let Ok(secs) = b.parse::<u64>() {
                        if secs == 0 {
                            return Err("[prompt] timeout seconds must be >= 1".to_owned());
                        }
                        timeout_secs = secs;
                    } else if let Some(pt) = PromptType::parse(b) {
                        prompt_type = pt;
                    } else {
                        return Err(format!("[prompt] invalid parameter '{b}'"));
                    }
                }
            }
            [a, b, c] => {
                if let Ok(secs) = a.parse::<u64>() {
                    if secs == 0 {
                        return Err("[prompt] timeout seconds must be >= 1".to_owned());
                    }
                    timeout_secs = secs;
                    var_name = Some(validate_var_name(b, "[prompt]")?);
                    prompt_type = PromptType::parse(c)
                        .ok_or_else(|| format!("[prompt] unknown type '{c}'"))?;
                } else {
                    var_name = Some(validate_var_name(a, "[prompt]")?);
                    let secs: u64 = b
                        .parse()
                        .map_err(|_| format!("[prompt] invalid timeout '{b}'"))?;
                    if secs == 0 {
                        return Err("[prompt] timeout seconds must be >= 1".to_owned());
                    }
                    timeout_secs = secs;
                    prompt_type = PromptType::parse(c)
                        .ok_or_else(|| format!("[prompt] unknown type '{c}'"))?;
                }
            }
            _ => {
                return Err(
                    "[prompt] too many parameters (expected [prompt:timeout:var:type])".to_owned(),
                );
            }
        }
    }

    Ok(ParsedAction::Prompt {
        timeout_secs,
        var_name,
        prompt_type,
        prompt_text: payload.to_owned(),
    })
}

fn validate_var_name(raw: &str, tag: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(format!(
            "{tag} variable name '{trimmed}' must contain only ASCII letters, digits or '_'"
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn parse_sound_action(payload: &str) -> Result<ParsedAction, String> {
    let mut parts = payload.split_whitespace();
    let Some(sound_id) = parts.next() else {
        return Err("[sound] requires a sound identifier".to_owned());
    };
    let volume = match parts.next() {
        Some(v) => v
            .parse::<f32>()
            .map_err(|_| format!("[sound] invalid volume '{v}'"))?,
        None => 1.0,
    };
    let pitch = match parts.next() {
        Some(p) => p
            .parse::<f32>()
            .map_err(|_| format!("[sound] invalid pitch '{p}'"))?,
        None => 1.0,
    };
    Ok(ParsedAction::Sound {
        sound_id: sound_id.to_owned(),
        volume,
        pitch,
    })
}

fn parse_title_action(payload: &str) -> Result<ParsedAction, String> {
    if payload.is_empty() {
        return Err("[title] requires title text".to_owned());
    }
    let parts: Vec<&str> = payload.split('|').collect();
    let title = parts[0].trim().to_owned();
    let subtitle = parts
        .get(1)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let (fade_in, stay, fade_out) = if let Some(timing_str) = parts.get(2) {
        let nums: Vec<&str> = timing_str.split_whitespace().collect();
        if nums.len() != 3 {
            return Err(
                "[title] timing section must have 3 ints: 'fadeIn stay fadeOut'".to_owned(),
            );
        }
        let fi: i32 = nums[0]
            .parse()
            .map_err(|_| format!("[title] invalid fadeIn '{}'", nums[0]))?;
        let st: i32 = nums[1]
            .parse()
            .map_err(|_| format!("[title] invalid stay '{}'", nums[1]))?;
        let fo: i32 = nums[2]
            .parse()
            .map_err(|_| format!("[title] invalid fadeOut '{}'", nums[2]))?;
        (fi, st, fo)
    } else {
        (10, 50, 10)
    };

    Ok(ParsedAction::Title {
        title,
        subtitle,
        fade_in,
        stay,
        fade_out,
    })
}

fn parse_item_and_amount(payload: &str, tag: &str) -> Result<(String, u32), String> {
    let mut parts = payload.split_whitespace();
    let Some(material) = parts.next() else {
        return Err(format!("{tag} requires an item id"));
    };
    let amount = match parts.next() {
        Some(raw) => {
            let parsed: u32 = raw
                .parse()
                .map_err(|_| format!("{tag} invalid item amount '{raw}'"))?;
            if parsed == 0 {
                return Err(format!("{tag} item amount must be >= 1"));
            }
            parsed
        }
        None => 1,
    };
    Ok((material.to_owned(), amount))
}

fn parse_deliver_item(payload: &str) -> Result<ParsedAction, String> {
    let mut parts = payload.splitn(3, char::is_whitespace);
    let Some(material) = parts.next().filter(|s| !s.is_empty()) else {
        return Err("[deliver_item] requires an item id".to_owned());
    };
    let amount = match parts.next().filter(|s| !s.is_empty()) {
        Some(raw) => {
            let parsed: u32 = raw
                .parse()
                .map_err(|_| format!("[deliver_item] invalid amount '{raw}'"))?;
            if parsed == 0 {
                return Err("[deliver_item] amount must be >= 1".to_owned());
            }
            parsed
        }
        None => 1,
    };
    let note = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("ExaMenus delivery")
        .to_owned();
    Ok(ParsedAction::DeliverItem {
        material: material.to_owned(),
        amount,
        note,
    })
}

fn parse_exp_amount(payload: &str, tag: &str) -> Result<(i32, bool), String> {
    let token = payload.trim();
    if token.is_empty() {
        return Err(format!("{tag} requires an amount (e.g. '100' or '5L')"));
    }
    let (num_str, is_levels) = if let Some(stripped) =
        token.strip_suffix('L').or_else(|| token.strip_suffix('l'))
    {
        (stripped, true)
    } else {
        (token, false)
    };
    let amount: i32 = num_str
        .parse()
        .map_err(|_| format!("{tag} invalid exp amount '{token}'"))?;
    if amount <= 0 {
        return Err(format!("{tag} amount must be > 0"));
    }
    Ok((amount, is_levels))
}

fn parse_money_args(payload: &str, tag: &str) -> Result<(String, Option<String>), String> {
    let mut parts = payload.split_whitespace();
    let Some(amount) = parts.next() else {
        return Err(format!("{tag} requires an amount"));
    };
    let currency = parts.next().map(str::to_owned);
    Ok((amount.to_owned(), currency))
}

fn parse_connect_action(payload: &str) -> Result<ParsedAction, String> {
    let token = payload.trim();
    if token.is_empty() {
        return Err("[connect] requires host or host:port".to_owned());
    }
    if let Some((host, port_s)) = token.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("[connect] empty host in '{token}'"));
        }
        let port: u16 = port_s
            .parse()
            .map_err(|_| format!("[connect] invalid port '{port_s}'"))?;
        Ok(ParsedAction::Connect {
            host: host.to_owned(),
            port,
        })
    } else {
        Ok(ParsedAction::Connect {
            host: token.to_owned(),
            port: 25565,
        })
    }
}

fn apply_action_placeholders(
    snapshot: &PlaceholderSnapshot,
    var_overrides: &HashMap<String, String>,
    raw: &str,
) -> String {
    if var_overrides.is_empty() {
        return snapshot.apply(raw);
    }
    let mut text = raw.to_owned();
    for (k, v) in var_overrides {
        let token = format!("%{k}%");
        if text.contains(&token) {
            text = text.replace(&token, v);
        }
    }
    snapshot.apply(&text)
}

fn format_math_number(val: f64) -> String {
    if (val - val.round()).abs() < 1e-9 && val.abs() < (i64::MAX as f64) {
        (val.round() as i64).to_string()
    } else {
        let s = format!("{val:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Выполняет последовательность действий для игрока.
///
/// При атомарном отказе (`[take_money]`, `[take_item]`, `[take_exp]`) автоматически
/// откатывает все предыдущие списания в этой же цепочке (компенсирующий возврат)
/// и возвращает [`ActionOutcome::Aborted`].
pub async fn execute_actions(actions: &[String], ctx: &ActionExecContext<'_>) -> ActionOutcome {
    let mut needs_refresh = false;
    let eco_cfg = &ctx.cfg.economy;
    let mut rollback_log: Vec<RollbackOp> = Vec::new();
    let mut var_overrides: HashMap<String, String> = HashMap::new();

    for (idx, raw) in actions.iter().enumerate() {
        let resolved = apply_action_placeholders(ctx.snapshot, &var_overrides, raw);
        let parsed = match parse_action(&resolved) {
            Ok(a) => a,
            Err(err) => {
                tracing::warn!(
                    menu = ctx.menu_id,
                    button = ?ctx.button_id,
                    action = %raw,
                    error = %err,
                    "skipping invalid menu action"
                );
                continue;
            }
        };

        match parsed {
            ParsedAction::OpenMenu { menu_id, args } => {
                return ActionOutcome::OpenMenu { menu_id, args };
            }
            ParsedAction::Back => return ActionOutcome::Back,
            ParsedAction::NextPage => return ActionOutcome::NextPage,
            ParsedAction::PrevPage => return ActionOutcome::PrevPage,
            ParsedAction::Close => return ActionOutcome::Close,
            ParsedAction::Refresh => {
                needs_refresh = true;
            }
            ParsedAction::SetVar { name, value } => {
                if let Some(locals_lock) = ctx.locals {
                    let mut map = locals_lock
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    map.insert(name.clone(), value.clone());
                }
                var_overrides.insert(name, value);
                needs_refresh = true;
            }
            ParsedAction::MathVar {
                name,
                op,
                delta,
                min,
                max,
            } => {
                let current_raw = var_overrides
                    .get(&name)
                    .cloned()
                    .or_else(|| {
                        ctx.locals.and_then(|lock| {
                            lock.read()
                                .unwrap_or_else(PoisonError::into_inner)
                                .get(&name)
                                .cloned()
                        })
                    })
                    .unwrap_or_else(|| "0".to_owned());
                let cur = current_raw
                    .trim()
                    .replace(',', ".")
                    .parse::<f64>()
                    .unwrap_or(0.0);
                let next_raw = match op {
                    MathOp::Add => cur + delta,
                    MathOp::Sub => cur - delta,
                    MathOp::Mul => cur * delta,
                    MathOp::Div => {
                        if delta.abs() < 1e-12 {
                            tracing::warn!(menu = ctx.menu_id, var = %name, "[math_var] division by zero skipped");
                            continue;
                        }
                        cur / delta
                    }
                };
                let mut clamped = next_raw;
                if let Some(lo) = min {
                    clamped = clamped.max(lo);
                }
                if let Some(hi) = max {
                    clamped = clamped.min(hi);
                }
                let formatted = format_math_number(clamped);
                if let Some(locals_lock) = ctx.locals {
                    let mut map = locals_lock
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    map.insert(name.clone(), formatted.clone());
                }
                var_overrides.insert(name, formatted);
                needs_refresh = true;
            }
            ParsedAction::Message(text) => {
                ctx.player.send_system_message(legacy(&text), false);
            }
            ParsedAction::Broadcast(text) => {
                for online in ctx.server.get_all_players() {
                    online.send_system_message(legacy(&text), false);
                }
            }
            ParsedAction::Sound {
                sound_id,
                volume,
                pitch,
            } => {
                let normalized = normalize_item_key(&sound_id);
                ctx.player
                    .play_custom_sound(&normalized, SoundCategory::Master, volume, pitch);
            }
            ParsedAction::Title {
                title,
                subtitle,
                fade_in,
                stay,
                fade_out,
            } => {
                ctx.player.send_title_animation(fade_in, stay, fade_out);
                ctx.player.show_title(legacy(&title));
                if let Some(sub) = subtitle {
                    ctx.player.show_subtitle(legacy(&sub));
                }
            }
            ParsedAction::ActionBar(text) => {
                ctx.player.show_actionbar(legacy(&text));
            }
            ParsedAction::PlayerCommand(cmd) => {
                let _ = ctx.player.perform_command(cmd).await;
            }
            ParsedAction::Chat(msg) => {
                ctx.player.chat(msg).await;
            }
            ParsedAction::ConsoleCommand(cmd) => {
                tracing::warn!(
                    menu = ctx.menu_id,
                    button = ?ctx.button_id,
                    command = %cmd,
                    "[console] action requested, but Pumpkin plugin host API does not currently expose console command dispatch"
                );
                send_localized_player(ctx, "action.console_unsupported", &[]);
            }
            ParsedAction::GiveItem { material, amount } => {
                give_item_with_mailbox_fallback(ctx, eco_cfg, &material, amount).await;
            }
            ParsedAction::DeliverItem {
                material,
                amount,
                note,
            } => {
                deliver_item_direct(ctx, eco_cfg, &material, amount, &note).await;
            }
            ParsedAction::TakeItem { material, amount } => {
                let key = normalize_item_key(&material);
                let inv = ctx.player.get_inventory().as_inventory();
                if inv.count_item(&key) < amount {
                    let amt_s = amount.to_string();
                    let label = short_item_key(&key);
                    send_localized_player(
                        ctx,
                        "item.insufficient",
                        &[("amount", &amt_s), ("item", label)],
                    );
                    rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                    return ActionOutcome::Aborted;
                }
                let leftover = inv.remove_by_id(key.clone(), amount).await;
                let taken = amount.saturating_sub(leftover);
                if taken > 0 {
                    rollback_log.push(RollbackOp::TakeItem { key, amount: taken });
                }
                if leftover > 0 {
                    rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                    return ActionOutcome::Aborted;
                }
            }
            ParsedAction::GiveExp { amount, is_levels } => {
                if is_levels {
                    ctx.player.add_experience_levels(amount).await;
                } else {
                    ctx.player.add_experience_points(amount).await;
                }
            }
            ParsedAction::TakeExp { amount, is_levels } => {
                if is_levels {
                    if ctx.player.get_experience_level() < amount {
                        send_localized_player(ctx, "exp.insufficient", &[]);
                        rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                        return ActionOutcome::Aborted;
                    }
                    ctx.player.add_experience_levels(-amount).await;
                    rollback_log.push(RollbackOp::TakeExp {
                        amount,
                        is_levels: true,
                    });
                } else {
                    if ctx.player.get_experience_points() < amount {
                        send_localized_player(ctx, "exp.insufficient", &[]);
                        rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                        return ActionOutcome::Aborted;
                    }
                    ctx.player.add_experience_points(-amount).await;
                    rollback_log.push(RollbackOp::TakeExp {
                        amount,
                        is_levels: false,
                    });
                }
            }
            ParsedAction::TakeMoney { amount, currency } => {
                let Some(money) = parse_money_amount(&amount, eco_cfg, currency.as_deref()) else {
                    send_localized_player(
                        ctx,
                        "eco.error",
                        &[("reason", "invalid amount format")],
                    );
                    rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                    return ActionOutcome::Aborted;
                };
                let reason = format!(
                    "menu:{}{}",
                    ctx.menu_id,
                    ctx.button_id
                        .map(|b| format!(":{b}"))
                        .unwrap_or_default()
                );
                let idem_key = format!(
                    "em:{}:{}:{}:w:{}",
                    ctx.player_uuid.0, ctx.menu_id, ctx.click_seq, idx
                );
                match eco_withdraw(
                    eco_cfg,
                    ctx.player_uuid,
                    money,
                    currency.clone(),
                    reason.clone(),
                    Some(idem_key.clone()),
                )
                .await
                {
                    Ok(resp) => {
                        tracing::debug!(
                            menu = ctx.menu_id,
                            tx_id = resp.tx_id,
                            new_balance_minor = resp.new_balance_minor,
                            "menu [take_money] succeeded"
                        );
                        rollback_log.push(RollbackOp::EcoWithdraw {
                            money,
                            currency,
                            reason,
                            idem_key,
                        });
                    }
                    Err(err) => {
                        notify_eco_error(ctx, &eco_cfg.plugin_name, &amount, &err.code, &err.message);
                        rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                        return ActionOutcome::Aborted;
                    }
                }
            }
            ParsedAction::GiveMoney { amount, currency } => {
                let Some(money) = parse_money_amount(&amount, eco_cfg, currency.as_deref()) else {
                    send_localized_player(
                        ctx,
                        "eco.error",
                        &[("reason", "invalid amount format")],
                    );
                    rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                    return ActionOutcome::Aborted;
                };
                let reason = format!(
                    "menu:{}{}",
                    ctx.menu_id,
                    ctx.button_id
                        .map(|b| format!(":{b}"))
                        .unwrap_or_default()
                );
                let idem_key = format!(
                    "em:{}:{}:{}:d:{}",
                    ctx.player_uuid.0, ctx.menu_id, ctx.click_seq, idx
                );
                match eco_deposit(
                    eco_cfg,
                    ctx.player_uuid,
                    money,
                    currency,
                    reason,
                    Some(idem_key),
                )
                .await
                {
                    Ok(resp) => {
                        tracing::debug!(
                            menu = ctx.menu_id,
                            tx_id = resp.tx_id,
                            new_balance_minor = resp.new_balance_minor,
                            "menu [give_money] succeeded"
                        );
                    }
                    Err(err) => {
                        notify_eco_error(ctx, &eco_cfg.plugin_name, &amount, &err.code, &err.message);
                        rollback_takes(ctx, eco_cfg, &mut rollback_log).await;
                        return ActionOutcome::Aborted;
                    }
                }
            }
            ParsedAction::Connect { host, port } => {
                let _ = ctx.player.transfer(host, port).await;
                return ActionOutcome::Close;
            }
            ParsedAction::OpenEnderChest => {
                return ActionOutcome::OpenEnderChest;
            }
            ParsedAction::Delay { ticks } => {
                let remaining = actions[idx + 1..].to_vec();
                if !remaining.is_empty() {
                    return ActionOutcome::Delay {
                        ticks,
                        remaining,
                        refresh_before_delay: needs_refresh,
                    };
                }
            }
            ParsedAction::Prompt {
                timeout_secs,
                var_name,
                prompt_type,
                prompt_text,
            } => {
                let remaining = actions[idx + 1..].to_vec();
                return ActionOutcome::Prompt {
                    timeout_secs,
                    var_name,
                    prompt_type,
                    prompt_text,
                    remaining,
                };
            }
            ParsedAction::Confirm { title, message } => {
                let remaining = actions[idx + 1..].to_vec();
                if !remaining.is_empty() {
                    return ActionOutcome::Confirm {
                        title,
                        message,
                        remaining,
                    };
                }
            }
        }
    }

    if needs_refresh {
        ActionOutcome::Refresh
    } else {
        ActionOutcome::Continue
    }
}

async fn rollback_takes(
    ctx: &ActionExecContext<'_>,
    eco_cfg: &EconomyIntegrationConfig,
    log: &mut Vec<RollbackOp>,
) {
    if log.is_empty() {
        return;
    }
    tracing::warn!(
        menu = ctx.menu_id,
        button = ?ctx.button_id,
        ops = log.len(),
        "rolling back earlier takes after aborted action chain"
    );
    while let Some(op) = log.pop() {
        match op {
            RollbackOp::EcoWithdraw {
                money,
                currency,
                reason,
                idem_key,
            } => {
                let _ = eco_deposit(
                    eco_cfg,
                    ctx.player_uuid,
                    money,
                    currency,
                    format!("refund:{reason}"),
                    Some(format!("{idem_key}:refund")),
                )
                .await;
            }
            RollbackOp::TakeItem { key, amount } => {
                give_item_with_mailbox_fallback(ctx, eco_cfg, &key, amount).await;
            }
            RollbackOp::TakeExp { amount, is_levels } => {
                if is_levels {
                    ctx.player.add_experience_levels(amount).await;
                } else {
                    ctx.player.add_experience_points(amount).await;
                }
            }
        }
    }
}

async fn build_action_item_stack(
    ctx: &ActionExecContext<'_>,
    material: &str,
    chunk: u8,
) -> Option<ItemStack> {
    if let Some(tpl_name) = material.strip_prefix(TEMPLATE_ITEM_PREFIX) {
        let Some(tpl_btn) = ctx.registry.get_compiled_template(tpl_name.trim()) else {
            tracing::warn!(
                menu = ctx.menu_id,
                template = tpl_name,
                "[give_item]/[deliver_item] references unknown template"
            );
            return None;
        };
        let locale = ctx.app.player_langs.resolve_for_player(ctx.player);
        let default_locale = ctx.app.i18n.default_locale();
        let spec = build_button_item_spec(&tpl_btn, ctx.snapshot, &locale, &default_locale, Some(chunk));
        Some(spec.build_stack().await)
    } else {
        let key = normalize_item_key(material);
        Some(ItemStack::of(&key, chunk))
    }
}

async fn give_item_with_mailbox_fallback(
    ctx: &ActionExecContext<'_>,
    eco_cfg: &EconomyIntegrationConfig,
    material: &str,
    total_amount: u32,
) {
    let inv = ctx.player.get_inventory();
    let mut remaining = total_amount;
    let mut delivered_to_mailbox = false;

    while remaining > 0 {
        let chunk = remaining.min(64) as u8;
        remaining -= u32::from(chunk);
        let Some(stack) = build_action_item_stack(ctx, material, chunk).await else {
            return;
        };
        let drop_if_full = !eco_cfg.deliver_overflow_to_mailbox;

        if let Some(leftover) = inv.give_item(stack, drop_if_full).await {
            if eco_cfg.deliver_overflow_to_mailbox
                && let Ok(Some(snap)) = ItemSnapshot::from_stack(&leftover).await
            {
                let note = format!("ExaMenus ({})", ctx.menu_id);
                if eco_deliver_item(eco_cfg, ctx.player_uuid, snap, note)
                    .await
                    .is_ok()
                {
                    delivered_to_mailbox = true;
                    continue;
                }
            }
            ctx.player.drop_item(leftover).await;
        }
    }

    if delivered_to_mailbox {
        send_localized_player(ctx, "eco.delivered_mailbox", &[]);
    }
}

async fn deliver_item_direct(
    ctx: &ActionExecContext<'_>,
    eco_cfg: &EconomyIntegrationConfig,
    material: &str,
    total_amount: u32,
    note: &str,
) {
    let mut remaining = total_amount;
    let mut any_mailed = false;

    while remaining > 0 {
        let chunk = remaining.min(64) as u8;
        remaining -= u32::from(chunk);
        let Some(stack) = build_action_item_stack(ctx, material, chunk).await else {
            return;
        };

        if let Ok(Some(snap)) = ItemSnapshot::from_stack(&stack).await
            && eco_deliver_item(eco_cfg, ctx.player_uuid, snap, note.to_owned())
                .await
                .is_ok()
        {
            any_mailed = true;
            continue;
        }

        let _ = ctx.player.get_inventory().give_item(stack, true).await;
    }

    if any_mailed {
        send_localized_player(ctx, "eco.delivered_mailbox", &[]);
    }
}

fn send_localized_player(ctx: &ActionExecContext<'_>, key: &str, args: &[(&str, &str)]) {
    let locale = ctx.app.player_langs.resolve_for_player(ctx.player);
    let msg = ctx.app.i18n.tr(&locale, key, args);
    let pfx = ctx.app.prefix();
    ctx.player.send_system_message(pfx.legacy(&msg), false);
}

fn notify_eco_error(
    ctx: &ActionExecContext<'_>,
    plugin_name: &str,
    amount: &str,
    code: &IpcErrorCode,
    message: &str,
) {
    match code {
        IpcErrorCode::InsufficientFunds => {
            send_localized_player(ctx, "eco.insufficient_funds", &[("amount", amount)]);
        }
        IpcErrorCode::Conflict => {
            send_localized_player(ctx, "eco.frozen", &[]);
        }
        IpcErrorCode::TransportFailed | IpcErrorCode::UnknownOp => {
            send_localized_player(ctx, "eco.unavailable", &[("plugin", plugin_name)]);
        }
        _ => {
            send_localized_player(ctx, "eco.error", &[("reason", message)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_core_action_tags() {
        assert_eq!(
            parse_action("[open_menu] shop_hub").unwrap(),
            ParsedAction::OpenMenu {
                menu_id: "shop_hub".to_owned(),
                args: Vec::new(),
            }
        );
        assert_eq!(
            parse_action("[open_menu] pay_confirm Steve 150").unwrap(),
            ParsedAction::OpenMenu {
                menu_id: "pay_confirm".to_owned(),
                args: vec!["Steve".to_owned(), "150".to_owned()],
            }
        );
        assert_eq!(parse_action("[back]").unwrap(), ParsedAction::Back);
        assert_eq!(parse_action("[next_page]").unwrap(), ParsedAction::NextPage);
        assert_eq!(parse_action("[prev_page]").unwrap(), ParsedAction::PrevPage);
        assert_eq!(parse_action("[close]").unwrap(), ParsedAction::Close);
        assert_eq!(parse_action("[refresh]").unwrap(), ParsedAction::Refresh);
        assert_eq!(
            parse_action("[set_var] qty 5").unwrap(),
            ParsedAction::SetVar {
                name: "qty".to_owned(),
                value: "5".to_owned(),
            }
        );
        assert_eq!(
            parse_action("[math_var] qty + 1 1 64").unwrap(),
            ParsedAction::MathVar {
                name: "qty".to_owned(),
                op: MathOp::Add,
                delta: 1.0,
                min: Some(1.0),
                max: Some(64.0),
            }
        );
        assert_eq!(
            parse_action("[confirm:&6Purchase] &eBuy sword for 50?").unwrap(),
            ParsedAction::Confirm {
                title: Some("&6Purchase".to_owned()),
                message: "&eBuy sword for 50?".to_owned(),
            }
        );
        assert_eq!(
            parse_action("[give_item] @template:vip_sword 1").unwrap(),
            ParsedAction::GiveItem {
                material: "@template:vip_sword".to_owned(),
                amount: 1,
            }
        );
        assert_eq!(
            parse_action("[sound] minecraft:ui.button.click 0.7 1.2").unwrap(),
            ParsedAction::Sound {
                sound_id: "minecraft:ui.button.click".to_owned(),
                volume: 0.7,
                pitch: 1.2,
            }
        );
        assert_eq!(
            parse_action("[title] &6Hello | &7World | 5 40 10").unwrap(),
            ParsedAction::Title {
                title: "&6Hello".to_owned(),
                subtitle: Some("&7World".to_owned()),
                fade_in: 5,
                stay: 40,
                fade_out: 10,
            }
        );
        assert_eq!(
            parse_action("[take_money] 50.25 gems").unwrap(),
            ParsedAction::TakeMoney {
                amount: "50.25".to_owned(),
                currency: Some("gems".to_owned()),
            }
        );
        assert_eq!(
            parse_action("[give_exp] 5L").unwrap(),
            ParsedAction::GiveExp {
                amount: 5,
                is_levels: true,
            }
        );
        assert_eq!(
            parse_action("[connect] play.example.com:25566").unwrap(),
            ParsedAction::Connect {
                host: "play.example.com".to_owned(),
                port: 25566,
            }
        );
        assert_eq!(
            parse_action("[delay] 20").unwrap(),
            ParsedAction::Delay { ticks: 20 }
        );
        assert_eq!(
            parse_action("[prompt] &eEnter amount:").unwrap(),
            ParsedAction::Prompt {
                timeout_secs: 30,
                var_name: None,
                prompt_type: PromptType::Text,
                prompt_text: "&eEnter amount:".to_owned(),
            }
        );
        assert_eq!(
            parse_action("[prompt:45:target_player:online_player] &eType player name:").unwrap(),
            ParsedAction::Prompt {
                timeout_secs: 45,
                var_name: Some("target_player".to_owned()),
                prompt_type: PromptType::OnlinePlayer,
                prompt_text: "&eType player name:".to_owned(),
            }
        );
        assert_eq!(
            parse_action("[prompt:amount:int] &eEnter integer:").unwrap(),
            ParsedAction::Prompt {
                timeout_secs: 30,
                var_name: Some("amount".to_owned()),
                prompt_type: PromptType::Int,
                prompt_text: "&eEnter integer:".to_owned(),
            }
        );
    }

    #[test]
    fn rejects_invalid_actions() {
        assert!(parse_action("plain text without tag").is_err());
        assert!(parse_action("[unknown_tag] hello").is_err());
        assert!(parse_action("[open_menu]").is_err());
        assert!(parse_action("[delay] 0").is_err());
        assert!(parse_action("[give_item] minecraft:diamond 0").is_err());
        assert!(parse_action("[prompt]").is_err());
        assert!(parse_action("[prompt:0] hello").is_err());
        assert!(parse_action("[prompt:30:bad-var!] hello").is_err());
        assert!(parse_action("[prompt:30:var:invalid_type] hello").is_err());
        assert!(parse_action("[confirm]").is_err());
        assert!(parse_action("[set_var]").is_err());
        assert!(parse_action("[math_var] qty % 2").is_err());
        assert!(parse_action("[math_var] qty + 1 10 5").is_err());
    }
}
