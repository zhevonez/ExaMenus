# ExaMenus — Pumpkin Market Commands Reference (EN / RU)

Ready-to-paste fields for the **Pumpkin Market → Commands** form (`COMMAND`, `ALIASES`, `PERMISSION NODE`, `DESCRIPTION`).

---

### 1. `/menu`
- **COMMAND:** `menu <id> [args...]`
- **ALIASES:** *(leave empty)*
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Open any configured menu by its ID, with optional custom arguments.
- **DESCRIPTION (RUSSIAN):** Открывает любое настроенное меню по его ID (с необязательными аргументами).

---

### 2. `/examenus open`
- **COMMAND:** `examenus open <menu> [player] [args...]`
- **ALIASES:** `em open`
- **PERMISSION NODE:** `ExaMenus:open`
- **DESCRIPTION (AMERICAN ENGLISH):** Open a menu for yourself, or for another online player (opening for others requires `ExaMenus:admin`).
- **DESCRIPTION (RUSSIAN):** Открывает меню себе или другому игроку онлайн (для открытия другим требуется право `ExaMenus:admin`).

---

### 3. `/examenus list`
- **COMMAND:** `examenus list`
- **ALIASES:** `em list`
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Show all loaded menus, their sizes, and custom commands — click any entry in chat to open it.
- **DESCRIPTION (RUSSIAN):** Показывает список всех загруженных меню, их размеры и команды — можно кликнуть по любому меню в чате, чтобы открыть его.

---

### 4. `/examenus dialog`
- **COMMAND:** `examenus dialog <menu>`
- **ALIASES:** `em dialog`
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Open any configured menu as a native Java 1.21.6+ Dialog window.
- **DESCRIPTION (RUSSIAN):** Открывает любое меню в виде современного нативного диалогового окна Java 1.21.6+.

---

### 5. `/examenus edit`
- **COMMAND:** `examenus edit <menu>`
- **ALIASES:** `em edit`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Open the in-game visual menu editor to customize slots, icons, layers, and buttons without editing files manually.
- **DESCRIPTION (RUSSIAN):** Открывает визуальный редактор меню прямо в игре для настройки слотов, иконок, слоёв и кнопок без ручного редактирования файлов.

---

### 6. `/examenus create`
- **COMMAND:** `examenus create <id> [size]`
- **ALIASES:** `em create`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Create a new menu (`9x1`..`9x6`, `hopper`, `3x3`, `shulker`) and immediately open it in the visual editor.
- **DESCRIPTION (RUSSIAN):** Создаёт новое меню (`9x1`..`9x6`, `hopper`, `3x3`, `shulker`) и сразу открывает его в визуальном редакторе.

---

### 7. `/examenus clone`
- **COMMAND:** `examenus clone <source> <new_id>`
- **ALIASES:** `em clone`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Duplicate an existing menu under a new ID so you can quickly build variations.
- **DESCRIPTION (RUSSIAN):** Копирует существующее меню под новым ID для быстрого создания похожих экранов.

---

### 8. `/examenus giveitem`
- **COMMAND:** `examenus giveitem <menu> [player]`
- **ALIASES:** `em giveitem`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Give yourself or another player a special item that opens the chosen menu on Right-Click.
- **DESCRIPTION (RUSSIAN):** Выдаёт вам или другому игроку специальный предмет, который открывает выбранное меню по ПКМ.

---

### 9. `/examenus preview`
- **COMMAND:** `examenus preview <menu> [locale]`
- **ALIASES:** `em preview`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Safely preview a menu in any language and inspect button slots, priorities, and actions without triggering them.
- **DESCRIPTION (RUSSIAN):** Безопасный предпросмотр меню на любом языке с проверкой слотов, приоритетов и действий без их срабатывания.

---

### 10. `/examenus links`
- **COMMAND:** `examenus links [player|all]`
- **ALIASES:** `em links`
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Refresh Esc Pause Menu Server Links for yourself, a specific player, or everyone online (`player`/`all` requires `ExaMenus:admin`).
- **DESCRIPTION (RUSSIAN):** Обновляет ссылки в меню паузы Esc (Server Links) для себя, указанного игрока или всех онлайн (`player`/`all` требует `ExaMenus:admin`).

---

### 11. `/examenus validate`
- **COMMAND:** `examenus validate`
- **ALIASES:** `em validate`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Check all menu configs and templates for mistakes and display a clear report in chat.
- **DESCRIPTION (RUSSIAN):** Проверяет все файлы меню и шаблоны на ошибки и выводит понятный отчёт в чат.

---

### 12. `/examenus reload`
- **COMMAND:** `examenus reload`
- **ALIASES:** `em reload`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Reload settings, menus, templates, languages, and Server Links instantly without restarting the server.
- **DESCRIPTION (RUSSIAN):** Мгновенно перезагружает настройки, меню, шаблоны, языки и ссылки Server Links без перезапуска сервера.

---

### 13. `/examenus style`
- **COMMAND:** `examenus style [pumpkin|emerald|amethyst|ocean|brackets|arrow|dot|borders]`
- **ALIASES:** `em style`
- **PERMISSION NODE:** `ExaMenus:admin`
- **DESCRIPTION (AMERICAN ENGLISH):** Preview or switch ExaMenus chat color theme, prefix style, and GUI borders live.
- **DESCRIPTION (RUSSIAN):** Показывает или меняет цветовую тему чата, стиль префикса и рамки GUI в ExaMenus на лету.

---

### 14. `/examenus lang`
- **COMMAND:** `examenus lang [auto|en_us|ru_ru]`
- **ALIASES:** `em lang`
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Switch your personal display language for ExaMenus messages or reset it to automatic detection.
- **DESCRIPTION (RUSSIAN):** Переключает ваш личный язык сообщений ExaMenus или возвращает автоопределение по клиенту.

---

### 15. `/examenus help`
- **COMMAND:** `examenus help`
- **ALIASES:** `em help`
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Display the list of ExaMenus commands available to you.
- **DESCRIPTION (RUSSIAN):** Показывает список доступных вам команд ExaMenus.

---

### 16. `/examenus about`
- **COMMAND:** `examenus about`
- **ALIASES:** `em about`
- **PERMISSION NODE:** `ExaMenus:use`
- **DESCRIPTION (AMERICAN ENGLISH):** Show ExaMenus version and plugin information.
- **DESCRIPTION (RUSSIAN):** Показывает версию и информацию о плагине ExaMenus.
