# 🎨 ExaMenus — Interactive Menus, Forms & Dialogs for Pumpkin MC

Turn your Pumpkin server into a modern, polished Minecraft experience! ✨  
**ExaMenus** lets you build gorgeous chest GUIs, **Bedrock Forms**, **Java 1.21.6+ Native Dialogs**, and **Esc Server Links** — complete with an **in-game visual editor** so you don't even have to touch config files if you don't want to!

---

## 🌟 Why Server Owners Love ExaMenus

- 🧰 **In-Game Visual Editor** — Create and customize menus right inside Minecraft with `/em create` and `/em edit`. Drag items, edit buttons, add layers, and save with instant reload!
- 🖥️ **Cross-Platform Ready (Java & Bedrock)** — Build a menu once and display it as a classic Chest GUI, a clean **Bedrock Form**, or a sleek **Java 1.21.6+ Dialog** (`/em dialog`).
- ✨ **Ready Out of the Box** — Comes with starter menus (`/hub`, `/quickshop`, `/serverinfo`) pre-installed so you can test everything in seconds.
- 🧭 **Menu-Opener Items** — Give players a compass, book, or custom item with `/em giveitem <menu>` that opens a menu with a simple Right-Click.
- 🔗 **Esc Menu Server Links** — Add your Discord, Website, Store, or Rules right into the player's Minecraft Pause (`Esc`) menu!
- 🎬 **Animations, Pages & Smart Buttons** — Create animated icons, multi-page lists, confirmation popups, chat input prompts, button cooldowns, and conditional buttons (show different items based on permissions, items, or balance).
- 💰 **Seamless Exa Ecosystem Integration** — Works effortlessly with **ExaEconomy** (live balance placeholders, buy/sell buttons, safe mailbox delivery if inventory is full) and **ExaNPCs** (open any menu by clicking an NPC!).
- 👁️ **Safe Preview Mode** — Test how your menus look in English or Russian with `/em preview <menu> [locale]` without accidentally triggering commands or purchases.
- 🌍 **Bilingual (English & Russian)** — Automatically matches each player's Minecraft language, with manual switching via `/em lang`.

---

## 🚀 Quick Installation

1. Download **`ExaMenus.wasm`** from Pumpkin Market or Github Releases.
2. Drop it into your Pumpkin server's `plugins/` folder.
3. Start your server and approve the plugin's folder permissions (`fs.read.data`, `fs.write.data`).
4. Join your server and try **`/hub`**, **`/quickshop`**, or **`/em list`**! 🎉

---

## ⚡ Quick Start Commands

```text
/em list                   # See all loaded menus (click any to open!)
/menu main                 # Open the starter server menu
/em create warps 9x3       # Create a brand-new 3-row menu and open the visual editor
/em edit main              # Edit an existing menu directly in-game
/em giveitem main          # Get a Right-Click item that opens the "main" menu
/em preview main ru_ru     # Safely preview a menu in Russian
/em reload                 # Reload all menus, links, and settings instantly
```

> 📋 Looking for every command and alias? Check out **[COMMANDS.md](./COMMANDS.md)**.

---

## 🔑 Permissions

| Permission | Default | What it allows |
| :--- | :---: | :--- |
| `ExaMenus:use` | ✅ Everyone | Open menus via `/menu`, custom commands, menu items, `/em dialog`, `/em links`, `/em list`, and `/em lang` |
| `ExaMenus:open` | ✅ Everyone | Open menus using `/em open <menu>` |
| `ExaMenus:admin` | 🛡️ OP (Level 2) | Full management: visual editor (`/em edit`, `/em create`, `/em clone`), `/em giveitem`, `/em preview`, `/em validate`, `/em reload`, and opening menus for other players |

---

## 📁 Where Are My Files?

All configs are created automatically inside `plugins/ExaMenus/`:
- `config.json` — Main settings, prefix, default language, and Esc Server Links
- `menus/` — Your menu files (easy to edit, supports comments!)
- `templates/` — Reusable menu layouts and borders
- `locales/` — Customize any chat message in English (`en_us`) or Russian (`ru_ru`)

---

## 💬 Built for the Exa Ecosystem

Combine **ExaMenus** with:
- 🧍 **ExaNPCs** — Let players click an NPC to open any ExaMenus screen in one command (`/npc menu <npc> <menu>`).
- 💰 **ExaEconomy** — Add real shops, balance displays, and safe overflow mailbox deliveries directly to your buttons.
