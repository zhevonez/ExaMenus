use std::collections::BTreeMap;

use exa_core::config::ensure_default_file;
use exa_core::fs_safe::PluginFs;
use serde::{Deserialize, Serialize};

use crate::schema::{KnownLinkType, LocalizedString, ServerLinkDef};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExaMenusConfig {
    pub general: GeneralConfig,
    pub bedrock: BedrockConfig,
    pub server_links: ServerLinksConfig,
    pub economy: EconomyIntegrationConfig,
    pub placeholders: PlaceholderConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub default_language: String,
    pub prefix: String,
    pub menus_dir: String,
    pub templates_file: String,
    pub default_click_cooldown_ms: u64,
    pub persist_cooldowns_min_secs: u64,
    pub seed_example_menus: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_language: "ru_ru".to_owned(),
            prefix: "&8[&6&lExaMenus&8] &r".to_owned(),
            menus_dir: "menus".to_owned(),
            templates_file: "templates.jsonc".to_owned(),
            default_click_cooldown_ms: 150,
            persist_cooldowns_min_secs: 60,
            seed_example_menus: true,
        }
    }
}

/// Настройки автоматического рендера меню в нативные формы Bedrock Edition.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BedrockConfig {
    /// Если `true`, меню с `render_mode: "auto"` автоматически открываются Bedrock-игрокам как `SimpleForm`.
    pub auto_render_forms: bool,
}

impl Default for BedrockConfig {
    fn default() -> Self {
        Self {
            auto_render_forms: true,
        }
    }
}

/// Глобальные ссылки сервера для меню паузы Esc (Java 1.21+ Server Links).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerLinksConfig {
    pub enabled: bool,
    pub send_on_join: bool,
    pub links: Vec<ServerLinkDef>,
}

impl Default for ServerLinksConfig {
    fn default() -> Self {
        let mut discord_label = BTreeMap::new();
        discord_label.insert("ru_ru".to_owned(), "&9&lDiscord сообщества".to_owned());
        discord_label.insert("en_us".to_owned(), "&9&lCommunity Discord".to_owned());

        Self {
            enabled: true,
            send_on_join: true,
            links: vec![
                ServerLinkDef {
                    known: Some(KnownLinkType::Website),
                    label: None,
                    url: "https://pumpkinmc.org".to_owned(),
                    permission: None,
                },
                ServerLinkDef {
                    known: None,
                    label: Some(LocalizedString::ByLocale(discord_label)),
                    url: "https://discord.gg/pumpkinmc".to_owned(),
                    permission: None,
                },
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EconomyIntegrationConfig {
    pub plugin_name: String,
    pub decimals: u8,
    pub currency_decimals: BTreeMap<String, u8>,
    pub deliver_overflow_to_mailbox: bool,
}

impl Default for EconomyIntegrationConfig {
    fn default() -> Self {
        Self {
            plugin_name: "ExaEconomy".to_owned(),
            decimals: 2,
            currency_decimals: BTreeMap::new(),
            deliver_overflow_to_mailbox: true,
        }
    }
}

impl EconomyIntegrationConfig {
    /// Возвращает число знаков после запятой для указанной валюты (или дефолтной, если `None`).
    #[must_use]
    pub fn decimals_for(&self, currency: Option<&str>) -> u8 {
        if let Some(cur) = currency {
            let key = cur.trim().to_ascii_lowercase();
            if let Some(&dec) = self.currency_decimals.get(&key) {
                return dec;
            }
        }
        self.decimals
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaceholderConfig {
    /// Дополнительные плагины `Exa*` с поддержкой IPC v2 `exa.placeholders.resolve`.
    /// `ExaEconomy` (`eco_`) подключается автоматически.
    pub extra_ipc_plugins: Vec<PlaceholderPluginEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaceholderPluginEntry {
    pub plugin: String,
    #[serde(default)]
    pub prefixes: Vec<String>,
}

/// Создаёт стартовые `templates.jsonc` и примеры меню при первом запуске,
/// если `seed_example_menus = true` и файлы ещё не существуют.
pub fn seed_defaults_if_needed(fs: &PluginFs, cfg: &ExaMenusConfig) {
    if !cfg.general.seed_example_menus {
        return;
    }

    if let Err(err) = ensure_default_file(fs, &cfg.general.templates_file, DEFAULT_TEMPLATES_JSONC)
    {
        tracing::warn!(error = %err, file = %cfg.general.templates_file, "failed to seed default templates");
    }

    let menus_dir = cfg.general.menus_dir.trim_matches('/');
    let existing = fs.list_files_recursive(menus_dir).unwrap_or_default();
    let has_any_menu = existing.iter().any(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("jsonc")
            })
    });

    if !has_any_menu {
        let join = |file: &str| {
            if menus_dir.is_empty() {
                file.to_owned()
            } else {
                format!("{menus_dir}/{file}")
            }
        };

        for (file, body) in [
            ("main.jsonc", DEFAULT_MAIN_MENU_JSONC),
            ("shop_hub.jsonc", DEFAULT_SHOP_HUB_MENU_JSONC),
            ("info_dialog.jsonc", DEFAULT_INFO_DIALOG_MENU_JSONC),
        ] {
            let path = join(file);
            if let Err(err) = ensure_default_file(fs, &path, body) {
                tracing::warn!(error = %err, file = %path, "failed to seed default menu");
            }
        }
    }
}

pub const DEFAULT_TEMPLATES_JSONC: &str = r#"{
  // Глобальные шаблоны кнопок ExaMenus.
  // Подключаются в любом меню через поле "template": "<имя_шаблона>".
  "templates": {
    "border_dark": {
      "material": "minecraft:black_stained_glass_pane",
      "name": " ",
      "hide_tooltip": true
    },
    "border_gold": {
      "material": "minecraft:yellow_stained_glass_pane",
      "name": " ",
      "hide_tooltip": true
    },
    "close_button": {
      "material": "minecraft:barrier",
      "bedrock_image": "textures/blocks/barrier",
      "name": {
        "ru_ru": "&c&lЗакрыть",
        "en_us": "&c&lClose"
      },
      "lore": {
        "ru_ru": ["&7Нажмите, чтобы закрыть меню."],
        "en_us": ["&7Click to close this menu."]
      },
      "click_actions": [
        "[sound] minecraft:ui.button.click 0.6 0.9",
        "[close]"
      ]
    },
    "back_main": {
      "material": "minecraft:arrow",
      "bedrock_image": "textures/items/arrow",
      "name": {
        "ru_ru": "&e&l← Назад в главное меню",
        "en_us": "&e&l← Back to Main Menu"
      },
      "lore": {
        "ru_ru": ["&7Вернуться на стартовый экран."],
        "en_us": ["&7Return to the main screen."]
      },
      "click_actions": [
        "[sound] minecraft:ui.button.click 0.7 1.1",
        "[open_menu] main"
      ]
    }
  }
}
"#;

pub const DEFAULT_MAIN_MENU_JSONC: &str = r##########"{
  // Пример главного меню ExaMenus:
  // - Мультиязычность по локали клиента (ru_ru / en_us)
  // - Авто-рендер в Bedrock Form (render_mode: "auto")
  // - Живое автообновление (update_interval_ticks: 40) + анимация кадров (frame_interval_ticks: 20)
  // - Кулдаун кнопки с группой и слоем on_cooldown ('B')
  // - Интерактивный ввод в чате [prompt] ('Q') + переход в Java 1.21.6+ Dialog ('I')
  "title": {
    "ru_ru": "&6&lСерверное меню &8| &e%player_name%",
    "en_us": "&6&lServer Menu &8| &e%player_name%"
  },
  "render_mode": "auto",
  "update_interval_ticks": 40,
  "open_command": ["hub", "servermenu"],
  "bedrock": {
    "content": {
      "ru_ru": "&7Добро пожаловать, &e%player_name%&7!\n&7Баланс: &a%eco_balance_formatted% &8| &7Онлайн: &b%server_online%",
      "en_us": "&7Welcome, &e%player_name%&7!\n&7Balance: &a%eco_balance_formatted% &8| &7Online: &b%server_online%"
    }
  },
  "layout": [
    "#########",
    "#PBISQEC#",
    "#########"
  ],
  "open_actions": [
    "[sound] minecraft:block.chest.open 0.4 1.2"
  ],
  "items": {
    "#": {
      "template": "border_dark"
    },
    "vip_profile": {
      "layout_char": "P",
      "priority": 1,
      "material": "minecraft:player_head",
      "skull_owner": "%player_name%",
      "bedrock_image": "textures/items/gold_ingot",
      "name": {
        "ru_ru": "&6&l★ Профиль VIP &8(%player_name%)",
        "en_us": "&6&l★ VIP Profile &8(%player_name%)"
      },
      "glint": true,
      "lore": {
        "ru_ru": [
          "&7Баланс: &a%eco_balance_formatted%",
          "&7Мир: &f%player_world%",
          "&7Пинг: &e%player_ping% ms",
          "&7Онлайн сервера: &b%server_online%",
          "",
          "&6У вас активен VIP-статус!"
        ],
        "en_us": [
          "&7Balance: &a%eco_balance_formatted%",
          "&7World: &f%player_world%",
          "&7Ping: &e%player_ping% ms",
          "&7Players online: &b%server_online%",
          "",
          "&6You have active VIP status!"
        ]
      },
      "view_requirement": {
        "requirements": [
          { "type": "has_permission", "permission": "server.vip" }
        ]
      },
      "click_actions": [
        "[sound] minecraft:entity.experience_orb.pickup 0.7 1.2",
        "[message] &6[VIP] &f%player_name% &7| &a%eco_balance_formatted%"
      ]
    },
    "default_profile": {
      "layout_char": "P",
      "priority": 10,
      "material": "minecraft:player_head",
      "skull_owner": "%player_name%",
      "bedrock_image": "textures/items/compass_item",
      "name": {
        "ru_ru": "&e&lПрофиль &f%player_name%",
        "en_us": "&e&lProfile &f%player_name%"
      },
      "lore": {
        "ru_ru": [
          "&7Баланс: &a%eco_balance_formatted%",
          "&7Мир: &f%player_world%",
          "&7Пинг: &e%player_ping% ms",
          "&7Онлайн сервера: &b%server_online%",
          "",
          "&eНажмите, чтобы обновить данные"
        ],
        "en_us": [
          "&7Balance: &a%eco_balance_formatted%",
          "&7World: &f%player_world%",
          "&7Ping: &e%player_ping% ms",
          "&7Players online: &b%server_online%",
          "",
          "&eClick to refresh"
        ]
      },
      "click_actions": [
        "[sound] minecraft:ui.button.click 0.7 1.2",
        "[refresh]"
      ]
    },
    "bonus_on_cooldown": {
      "layout_char": "B",
      "priority": 1,
      "material": "minecraft:clock",
      "bedrock_image": "textures/items/clock_item",
      "cooldown_group": "main_quick_bonus",
      "name": {
        "ru_ru": "&7Бонус перезаряжается",
        "en_us": "&7Bonus on Cooldown"
      },
      "lore": {
        "ru_ru": [
          "&7Подождите ещё: &e%cooldown%",
          "&8Обновляется автоматически"
        ],
        "en_us": [
          "&7Time remaining: &e%cooldown%",
          "&8Updates automatically"
        ]
      },
      "view_requirement": {
        "requirements": [
          { "type": "on_cooldown", "key": "main_quick_bonus" }
        ]
      },
      "click_actions": [
        "[sound] minecraft:entity.villager.no 0.6 1.0"
      ]
    },
    "bonus_ready": {
      "layout_char": "B",
      "priority": 10,
      "material": "minecraft:sunflower",
      "bedrock_image": "textures/items/experience_bottle",
      "glint": true,
      "cooldown": "30s",
      "cooldown_group": "main_quick_bonus",
      "cooldown_bypass_permission": "examenus.admin",
      "name": {
        "ru_ru": "&6&lБыстрый бонус",
        "en_us": "&6&lQuick Bonus"
      },
      "lore": {
        "ru_ru": [
          "&7Получить небольшой бонус опыта",
          "&7Перезарядка: &e30s",
          "",
          "&a▸ Нажмите, чтобы забрать"
        ],
        "en_us": [
          "&7Claim a quick experience bonus",
          "&7Cooldown: &e30s",
          "",
          "&a▸ Click to claim"
        ]
      },
      "click_actions": [
        "[give_exp] 15",
        "[sound] minecraft:entity.player.levelup 0.7 1.3",
        "[message] &a+15 XP!",
        "[refresh]"
      ]
    },
    "I": {
      "material": "minecraft:book",
      "bedrock_image": "textures/items/book_normal",
      "name": {
        "ru_ru": "&b&lО сервере &8(Dialog)",
        "en_us": "&b&lServer Info &8(Dialog)"
      },
      "lore": {
        "ru_ru": [
          "&7Открывает нативный диалог",
          "&7Java 1.21.6+ (или форму на Bedrock)."
        ],
        "en_us": [
          "&7Opens a native Java 1.21.6+ Dialog",
          "&7(or a Bedrock Form automatically)."
        ]
      },
      "click_actions": [
        "[sound] minecraft:ui.button.click 0.7 1.1",
        "[open_menu] info_dialog"
      ]
    },
    "S": {
      "material": "minecraft:emerald",
      "bedrock_image": "textures/items/emerald",
      "frame_interval_ticks": 20,
      "frames": [
        {
          "material": "minecraft:emerald",
          "glint": false
        },
        {
          "material": "minecraft:emerald_block",
          "glint": true
        }
      ],
      "name": {
        "ru_ru": "&a&lБыстрый магазин",
        "en_us": "&a&lQuick Shop"
      },
      "lore": {
        "ru_ru": [
          "&7Покупка полезных предметов",
          "&7напрямую через &eExaEconomy IPC&7.",
          "",
          "&a▸ Нажмите, чтобы открыть"
        ],
        "en_us": [
          "&7Buy useful items directly",
          "&7via &eExaEconomy IPC&7.",
          "",
          "&a▸ Click to open"
        ]
      },
      "click_actions": [
        "[sound] minecraft:ui.button.click 0.7 1.1",
        "[open_menu] shop_hub"
      ]
    },
    "Q": {
      "material": "minecraft:writable_book",
      "bedrock_image": "textures/items/book_writable",
      "name": {
        "ru_ru": "&b&lОткрыть меню по ID",
        "en_us": "&b&lOpen Menu by ID"
      },
      "lore": {
        "ru_ru": [
          "&7Пример действия &f[prompt]&7:",
          "&7введите ID меню в чат (например &eshop_hub&7)."
        ],
        "en_us": [
          "&7Example of &f[prompt]&7:",
          "&7type a menu ID in chat (e.g. &eshop_hub&7)."
        ]
      },
      "click_actions": [
        "[prompt:30:target_menu] &bВведите ID меню для перехода (например, &eshop_hub&b):",
        "[open_menu] %target_menu%"
      ]
    },
    "E": {
      "material": "minecraft:ender_chest",
      "bedrock_image": "textures/blocks/ender_chest_front",
      "name": {
        "ru_ru": "&d&lЭндер-сундук",
        "en_us": "&d&lEnder Chest"
      },
      "lore": {
        "ru_ru": [
          "&7Открыть ваш личный эндер-сундук",
          "&7из любого места."
        ],
        "en_us": [
          "&7Open your personal ender chest",
          "&7from anywhere."
        ]
      },
      "click_actions": [
        "[sound] minecraft:block.ender_chest.open 0.6 1.0",
        "[open_enderchest]"
      ]
    },
    "C": {
      "template": "close_button"
    }
  }
}
"##########;

pub const DEFAULT_SHOP_HUB_MENU_JSONC: &str = r#"{
  // Пример магазина с нативной интеграцией ExaEconomy IPC v2:
  // - Мультиязычность по локали клиента (ru_ru / en_us)
  // - Автообновление баланса каждые 2 секунды (update_interval_ticks: 40)
  // - Проверка баланса (has_money) на слоях приоритета
  // - Атомарное списание [take_money] + безопасная выдача [give_item]
  "title": {
    "ru_ru": "&a&lБыстрый магазин &8| &e%eco_balance_formatted%",
    "en_us": "&a&lQuick Shop &8| &e%eco_balance_formatted%"
  },
  "size": "9x3",
  "update_interval_ticks": 40,
  "open_command": "quickshop",
  "items": {
    "border": {
      "template": "border_gold",
      "slots": ["0-8", "18-26"]
    },
    "golden_apple_can_buy": {
      "slot": 11,
      "priority": 1,
      "material": "minecraft:golden_apple",
      "bedrock_image": "textures/items/apple_golden",
      "amount": 4,
      "name": {
        "ru_ru": "&6&lЗолотые яблоки &8(x4)",
        "en_us": "&6&lGolden Apples &8(x4)"
      },
      "lore": {
        "ru_ru": [
          "&7Цена: &a50.00",
          "&7Ваш баланс: &e%eco_balance_formatted%",
          "",
          "&a✔ Нажмите, чтобы купить!"
        ],
        "en_us": [
          "&7Price: &a50.00",
          "&7Your balance: &e%eco_balance_formatted%",
          "",
          "&a✔ Click to purchase!"
        ]
      },
      "view_requirement": {
        "requirements": [
          { "type": "has_money", "amount": "50" }
        ]
      },
      "click_actions": [
        "[take_money] 50",
        "[give_item] minecraft:golden_apple 4",
        "[sound] minecraft:entity.player.levelup 0.6 1.4",
        "[message] &a+4x &6Golden Apple &7(-50.00)",
        "[refresh]"
      ]
    },
    "golden_apple_no_money": {
      "slot": 11,
      "priority": 10,
      "material": "minecraft:red_stained_glass_pane",
      "bedrock_image": "textures/blocks/barrier",
      "name": {
        "ru_ru": "&c&lЗолотые яблоки &8(x4)",
        "en_us": "&c&lGolden Apples &8(x4)"
      },
      "lore": {
        "ru_ru": [
          "&7Цена: &c50.00",
          "&7Ваш баланс: &e%eco_balance_formatted%",
          "",
          "&c✖ Недостаточно средств"
        ],
        "en_us": [
          "&7Price: &c50.00",
          "&7Your balance: &e%eco_balance_formatted%",
          "",
          "&c✖ Insufficient funds"
        ]
      },
      "click_actions": [
        "[sound] minecraft:entity.villager.no 0.7 1.0",
        "[message] &cNeed &e50.00&c!"
      ]
    },
    "exp_bundle": {
      "slot": 15,
      "material": "minecraft:experience_bottle",
      "bedrock_image": "textures/items/experience_bottle",
      "name": {
        "ru_ru": "&b&lНабор опыта &8(+5 уровней)",
        "en_us": "&b&lXP Bundle &8(+5 levels)"
      },
      "glint": true,
      "lore": {
        "ru_ru": [
          "&7Цена: &a100.00",
          "&7Мгновенно добавляет &b5 уровней&7.",
          "",
          "&e▸ Нажмите, чтобы купить"
        ],
        "en_us": [
          "&7Price: &a100.00",
          "&7Instantly grants &b5 XP levels&7.",
          "",
          "&e▸ Click to purchase"
        ]
      },
      "click_requirement": {
        "requirements": [
          { "type": "has_money", "amount": "100" }
        ],
        "deny_actions": [
          "[sound] minecraft:entity.villager.no 0.7 1.0",
          "[message] &cNeed &e100.00&c!"
        ]
      },
      "click_actions": [
        "[take_money] 100",
        "[give_exp] 5L",
        "[sound] minecraft:entity.player.levelup 0.7 1.2",
        "[message] &b+5 XP levels!",
        "[refresh]"
      ]
    },
    "back": {
      "template": "back_main",
      "slot": 22
    }
  }
}
"#;

pub const DEFAULT_INFO_DIALOG_MENU_JSONC: &str = r#"{
  // Пример меню в режиме Java 1.21.6+ Dialog (render_mode: "java_dialog"):
  // - На Java 1.21.6+ открывается нативное окно Dialog с кнопками и URL-ссылками
  // - На Bedrock Edition автоматически рендерится как SimpleForm
  "title": {
    "ru_ru": "&6&lИнформация о сервере",
    "en_us": "&6&lServer Information"
  },
  "size": "9x3",
  "render_mode": "java_dialog",
  "open_command": "serverinfo",
  "dialog": {
    "dialog_type": "multi_action",
    "can_close_with_escape": true,
    "button_width": 200,
    "body": [
      {
        "ru_ru": "&7Добро пожаловать, &e%player_name%&7! Онлайн: &b%server_online% &8| &7Ваш баланс: &a%eco_balance_formatted%",
        "en_us": "&7Welcome, &e%player_name%&7! Online: &b%server_online% &8| &7Your balance: &a%eco_balance_formatted%"
      }
    ]
  },
  "items": {
    "open_shop": {
      "slot": 11,
      "material": "minecraft:emerald",
      "bedrock_image": "textures/items/emerald",
      "name": {
        "ru_ru": "&aОткрыть магазин",
        "en_us": "&aOpen Shop"
      },
      "lore": {
        "ru_ru": ["&7Перейти в быстрый магазин"],
        "en_us": ["&7Go to the quick shop"]
      },
      "click_actions": [
        "[open_menu] shop_hub"
      ]
    },
    "website": {
      "slot": 13,
      "material": "minecraft:compass",
      "dialog_url": "https://pumpkinmc.org",
      "name": {
        "ru_ru": "&bСайт проекта (URL)",
        "en_us": "&bProject Website (URL)"
      },
      "lore": {
        "ru_ru": ["&7Открыть https://pumpkinmc.org в браузере"],
        "en_us": ["&7Open https://pumpkinmc.org in your browser"]
      },
      "click_actions": [
        "[message] &bhttps://pumpkinmc.org"
      ]
    },
    "back": {
      "template": "back_main",
      "slot": 15
    }
  }
}
"#;
