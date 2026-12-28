# Bulochka-h5 — Инструкция для AI-агентов и аналитиков: статы, ресерчи и антифрод

Это рабочее руководство для создания **новых статов**, **пользовательских Python-ресерчей** и **JSON-профилей антифрода** в Bulochka-h5 (`poker-desk`).

---

## 1. Где лежат файлы и движок

| Компонент | Установленный MSI (`%LOCALAPPDATA%\Programs\Bulochka-h5\`) | Сборка из исходников (репозиторий) | Назначение |
|---|---|---|---|
| Настольное приложение | `Bulochka-h5.exe` | `dist/Bulochka-h5.exe` | Нативное окно Windows (WebView2 + локальный HTTP-сервер) |
| Нативная библиотека (FFI) | `pokerdesk.dll` | `target/release/pokerdesk.dll` | Zero-copy доступ к `.pddb` и прямой оффлайн-доступ к `config.sqlite` из Python |
| Python SDK | `bindings/python/pokerdesk.py` | `bindings/python/pokerdesk.py` | Тонкая обёртка `ctypes` над `pokerdesk.dll` (работает даже без `127.0.0.1`) |
| CLI-движок *(опционально)* | *в MSI не входит — всё доступно через UI/HTTP/SDK* | `target/release/pokerdesk.exe` (`cargo build --release -p pd-cli`) | Headless-импорт, статы, раздачи, H2N3-конвертер, антифрод, запуск скриптов |
| Инструкция для AI-агентов | `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` | `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` | Актуальный путь отдаёт `GET /api/health` → `agent_guide_path` |
| Общие конфиги (попапы и статы) | `%LOCALAPPDATA%\Hand2Note 5\config.sqlite` | тот же или `--config-dir` / `HAND2NOTE5_CONFIG_DIR` | Не зависит от баз `.pddb` |
| Текущий порт и токен UI | `%LOCALAPPDATA%\Hand2Note 5\runtime.json` (или `runtime-<port>.json`) | тот же | Содержит `port`, `token`, `pid`, `version` для подключения к живому окну `Bulochka-h5.exe` (`runtime-<port>.json` при явном `--port <N>`, `runtime.json` при `--port 0`) |
| База рук | `D:\Hand2Note5\my_base.pddb\` | `D:\Hand2Note5\my_base.pddb\` | Сегментное `mmap`-хранилище v2 + `meta.sqlite` (`research_runs`, когорты, карантин) |

**Системное требование для `.py`-ресерчей:** установленный **Python 3.10+** в `PATH`. Сырые папки с руками (`C:\Poker\HandHistory`) и конфиги Hand2Note 3 (`C:\Program Files\Hand2Note\Config`) открываются **строго read-only**.

---

## 2. Неприкосновенные покерные и математические правила

Каждый стат, скрипт и отчёт обязан соблюдать 5 правил:

1. **Никогда не смешивать дисциплины.** Всегда фильтруй дисциплину явно: в raw-скане (`scan_hands_raw`) — целое `game_type` (`0 = NLH`, `1 = PLO4`, `2 = PLO5`, `3 = PLO6`, `4 = Short Deck`), а в статах — `query={"game_types": ["Nlh"]}`.
2. **Никаких медиан.** В таблицах, сводках и скрининге используй только `n`, `sum`, среднее арифметическое (`mean`), `min..max` и `std_dev` (`σ`). В SDK для этого есть `honest_summary(values)`.
3. **Взвешенные итоги вместо среднего по строкам.** Общий EV по бакетам — это `sum(ev_sum) / sum(n)`, а не среднее арифметическое шести средних.
4. **Нет выборки → `None` / `--`.** Никогда не подставляй `0` при `n == 0`.
5. **EV от точки решения (`ev_from_node`).** Формула:
   ```python
   ev_node_bb = (player.ev_net_units + ev.actor_invested_before) / float(hand.bb_units)
   ```
   Фолд в точке решения даёт ровно `0.00 bb`, а не потерю уже вложенных ранее фишек.

### 2.1 Контракт `subject`, `filter`/`query`, единицы и каталоги (строгая валидация!)

Неизвестные ключи в `query`, `filter`, `InspectStatRequest`, `UpsertCustomStatRequest`, `PreviewStatRequest` и `PlainBuilderSpec` **не игнорируются** (`deny_unknown_fields`) — движок сразу возвращает ошибку HTTP 400/422.

- **`subject` в HTTP API** (`/api/stats/preview`, `/api/stats/inspect`, `/api/popups/{id}/evaluate`, `/api/research/compare`):
  - весь пул: `{ "kind": "all" }`
  - один игрок: `{ "kind": "player", "player_id": 123 }`
  - алиас / когорта: `{ "kind": "alias", "alias_id": 1 }` или `{ "kind": "cohort", "cohort_id": 1 }`
  - фильтр румов: `{ "kind": "room", "rooms": ["Poker888", "PokerStars"] }`
- **Базовый встроенный каталог (`stats_catalog()` / `GET /api/stats/catalog`) — всё остальное создаётся явно:** проверяйте актуальный список встроенных и кастомных статов напрямую через `stats_catalog()` / `GET /api/stats/catalog` (сейчас включает **53 встроенных определения** и **82 числовых поля**, а также канонические позиции `EP1` / `EP2` / `MP` / `LJ` / `HJ` / `CO` / `BTN` / `SB` / `BB` через `canonical_position()`). Более детальные споты (сплиты по сайзингам, текстурам доски, типам банков `SRP`/`3BP`) создаются явно под свою задачу через кастомные `plain`/`expression` спецификации, импорт H2N3 Config или попапы из Каталога сообщества.
- **Сверяй ID статов:** список доступных базовых, кастомных и импортированных ID (например `VPIP`, `PFR`, `RFI_BTN` или ваши кастомные статы) проверяй через `stats_catalog()` / `GET /api/stats/catalog`, а точную логику/AST любого стата — через `GET /api/stats/def/{stat_id}` (`?popup_id=`). Несуществующий ID вернёт ошибку.
- **Raw scan vs QueryFilter:**
  - `db.scan_hands_raw(..., game_type=0)` использует константы из `bindings/python/pokerdesk.py`: `POS_*` (`POS_UNK..POS_BTN`), `ROOM_*` (`ROOM_POKER888..ROOM_CLAWPOKER`), `GAME_*` (`GAME_NLH=0..GAME_SHORT_DECK=4`), `FORMAT_*`, `CURRENCY_*`, `STREET_*`, `ACTION_*`, а также битовые маски `EV_FLAG_*`, `HAND_FLAG_*`, `PF_FLAG_*`.
  - `db.eval_stats(..., query={...})`, `db.inspect_cell(..., query={...})`, `db.preview_stat(..., query={...})` принимают **`QueryFilter`** со строгими PascalCase-enum:
    - `game_types`: `["Nlh"]` (допустимо `"Nlh"`, `"Plo4"`, `"Plo5"`, `"Plo6"`, `"ShortDeck"`)
    - `rooms`: `["PokerStars"]`, `["Poker888"]`, `["GGPoker"]`, `["Wpn"]`, `["Winamax"]`, `["IPoker"]`, `["CoinPoker"]`, `["Chico"]`, `["ClubGG"]`, `["Suprema"]` и т.д.
    - `positions`: строго PascalCase `["Utg", "Utg1", "Utg2", "Lj", "Hj", "Co", "Btn", "Sb", "Bb"]` (алиасы/верхний регистр `"UTG"`, `"BTN"` допустимы только в `PlainBuilderSpec` → `plain.positions`, но не в `QueryFilter`)
    - Числовые границы и флаги: `min_bb_units`, `max_bb_units`, `min_buyin_cents`, `max_buyin_cents`, `min_timestamp_utc`, `max_timestamp_utc`, `min_table_max`, `max_table_max`, `min_players`, `max_players`, `stack_filters`, `allin_mode`, `exclude_walks`, `only_with_hole_cards`, `board_texture_all/any/none`, `hand_flags_all/none`.
  - HTTP `POST /api/stats/preview` и `/api/stats/inspect` (ключ `filter`, в preview также алиас `query`) принимают **`FilterSpec`**: строки регистронезависимы (`"nlh"`, `"plo4"`, `"888"`, `"ps"`), лимиты задаются в BB (`min_bb`, `max_bb`), а глубина стека — через `stack_filters: [{"basis": "eff_stack_at_decision", "min_bb": 10.0, "max_bb": 40.0}]`.
  - **Быстрый список рук (`hands_only: true`):** в `POST /api/stats/inspect` режим `hands_only: true` пропускает тяжёлую агрегацию (возвращает `"stat_skipped": true`, реальный `stat_scope` и точную выборку рук); без `hands_only` также заполняются `stat.won_any_pot`, `stat.went_to_sd`, `stat.won_at_sd`.
- **Единицы и drilldown в SDK (`StatResult` / `DrilldownEntry`):**
  - `StatResult` содержит точные поля `actions`, `opps`, `pct` (`None` при `opps == 0` или нечастотном стате), `value` (`None` = `NO_DATA`), `ev_net_bb_total`, `ev_from_node_bb_total`, `net_bb_total`, `net_from_node_bb_total`, `won_any_pot_cases`, `went_to_sd_cases`, `won_at_sd_cases`, `lost_at_sd_cases` (полей `count`/`frequency_pct` в `StatResult` нет). Сайзинг задаётся в базисных пунктах (`10_000 bp = 100%` пота), EV/профит — в `bb`.
  - Разбивка рук по ячейке (`DrilldownEntry`): `db.inspect_cell(stat_id, ..., include_hands=True)['drilldown']['hands']` возвращает `hand_uid`, `player_id`, `position`, `hole_cards` (массив из 6 кодов карт `[u8; 6]` с фактической длиной `hole_len`), `combo_169`, `street`, `action`, `sizing_bp`, `net_bb`, `ev_net_bb`, `ev_from_node_bb`, `is_action`, `matched_stat_id`. Поля `board_cards` в `DrilldownEntry` нет — для полного борда и дерева действий вызовите `db.get_hand(hand_uid)` (или `GET /api/hands/{hand_uid}`).

---

## 3. Как создавать новые статы и попапы

Есть три равноценных пути: **визуальный редактор и конструктор в UI**, **полностью оффлайн Python SDK (`pokerdesk.dll`)** и **локальный HTTP API**.

### 3.1 Через интерфейс (WYSIWYG-редактор попапов + Конструктор статов)
- **Попапы:** вкладка `Попапы` → **`+ Новый`** (или кнопка редактирования на строке попапа / **`Редактировать`** на панели / меню `⋯` → **`Дублировать попап`** и **`Удалить попап`**). Внутри редактора доступны 4 стартовых шаблона, управление вкладками, объединение/разъединение ячеек, встроенный конструктор стата прямо для выбранной ячейки, метрики (`%`, `bb/100`, `EV bb/100`, `Число`), цветовые пороги и `Undo / Redo`.
- **Статы:** кнопка **`+ Стат`** на панели (или прямо из ячейки в редакторе попапа) → быстрые пресеты и конструктор с живым предпросмотром `Action / Miss`, проверкой формул и вставкой в попап за 1 клик.

### 3.2 Полностью оффлайн через Python SDK (`pokerdesk.dll`) — работает в Codex Work Mode и песочницах без `127.0.0.1`

Если песочница или Codex Work Mode блокирует локальный HTTP (`127.0.0.1`), агент работает **полностью оффлайн** напрямую через `bindings/python/pokerdesk.py` (`pokerdesk.dll`). Все изменения пишутся в `%LOCALAPPDATA%\Hand2Note 5\config.sqlite` (или в переданный `config_path`). Запущенный `Bulochka-h5.exe` автоматически отслеживает внешние записи в `config.sqlite` через SQLite `PRAGMA data_version` и сам сбрасывает кеши без перезапуска окна.

- **Методы `PokerDesk` (с открытой базой `.pddb`):**
  - `db.preview_stat(mode="plain"|"expression", plain=..., expression=..., player_id=..., alias_name=..., alias_id=..., query=..., sample_limit=10)` — компилирует черновик стата, считает по `.pddb` и возвращает `stat`, `action_hands`, `miss_hands`, `eval_ms`.
  - `db.stats_catalog(config_path=..., popup_id=...)`, `db.eval_stats(stat_ids, ..., alias_name=..., alias_id=..., config_path=..., popup_id=...)`, `db.inspect_cell(stat_id, ..., alias_name=..., alias_id=..., config_path=..., popup_id=...)` — учитывают глобальные алиасы из `config.sqlite`, кастомные статы и статы H2N3-попапов (`h2n_f_*` / `h2n_e_*` / `h2n:123`).
  - `db.list_aliases(config_path=...)`, `db.resolve_alias(alias_name=..., alias_id=..., config_path=...)` — список глобальных алиасов из `config.sqlite` и разрешение участников алиаса в `player_ids` открытой базы.
- **Standalone-функции (работают даже БЕЗ открытой базы `.pddb`, есть и как методы `db.*`):**
  - `list_aliases(config_path=...)` — список глобальных алиасов из `config.sqlite`.
  - `stats_catalog(config_path=...)` — полный каталог встроенных и кастомных статов + `numeric_fields`.
  - `list_custom_stats(category=..., config_path=...)`, `save_custom_stat(stat_id, name=..., kind=..., group=..., plain=..., expression=..., config_path=...)`, `delete_custom_stat(stat_id, config_path=...)`.
  - `list_popups(config_path=...)`, `get_popup(popup_id=..., name=..., config_path=...)`, `save_popup(popup, popup_id=..., overwrite=..., config_path=...)`, `add_stat_to_popup(stat_id, popup_id=..., new_popup_name=..., page_id=..., new_page_title=..., label=..., metric=..., config_path=...)`, `delete_popup(popup_id=..., name=..., config_path=...)`.

- **Lifecycle `pokerdesk.dll` для C-ускорителей / FFI:** кэшируйте `HMODULE` один раз на процесс и не вызывайте `FreeLibrary` на `pokerdesk.dll` (начиная с `v5.0.125`, `pd_open_db` дополнительно закрепляет модуль в памяти через `GET_MODULE_HANDLE_EX_FLAG_PIN`, чтобы случайный `FreeLibrary` не выгрузил Rust TLS/глобальное состояние).

> **Важно про `action_kinds`:** список `["raise", "allin"]` работает как объединение (`OR`) — попадает и рейз, и олл-ин; для фильтра «только олл-ин рейз» используйте `"action_kinds": ["raise"]` + `"only_allin": true`.

```python
from pokerdesk import PokerDesk, save_custom_stat, add_stat_to_popup

with PokerDesk(r"D:\Hand2Note5\my_base.pddb", read_only=True) as db:
    prev = db.preview_stat(
        mode="plain",
        plain={
            "scope": "Flop",
            "is_pfa": True,
            "field_comparisons": ["n_bets == 0", "to_call_bb == 0", "n_short == 0", "nth == 0"],
            "action_kinds": ["bet"],
        },
    )
    print("Preview:", prev["stat"]["actions"], "/", prev["stat"]["opps"])

save_custom_stat(
    "OFFLINE_CBET_F",
    name="Offline Flop CBet",
    kind="plain",
    plain={
        "scope": "Flop",
        "is_pfa": True,
        "field_comparisons": ["n_bets == 0", "to_call_bb == 0", "n_short == 0", "nth == 0"],
        "action_kinds": ["bet"],
    },
)
add_stat_to_popup("OFFLINE_CBET_F", new_popup_name="Мои статы", new_page_title="Flop")
```

### 3.3 Через локальный HTTP API

Пока запущен `Bulochka-h5.exe` (`%LOCALAPPDATA%\Hand2Note 5\runtime.json` или `runtime-<port>.json` при явном `--port <N>`) или автономный `pokerdesk.exe serve <db.pddb> --port 8787` (файл `runtime*.json` не создаёт), доступны эндпоинты:

> **Авторизация сессии (v5.0.54+):** при запуске `Bulochka-h5.exe` создаёт одноразовый 256-битный `token` и записывает `{ "port": ..., "token": "..." }` в `%LOCALAPPDATA%\Hand2Note 5\runtime.json` (при `--port <N>` — в `runtime-<N>.json`, доступ только у текущего пользователя). Все HTTP-запросы к `/api/*` в Desktop-режиме обязаны передавать точный заголовок `Host: 127.0.0.1:<port>` и заголовок `X-H2N5-Token: <token>` (либо `Authorization: Bearer <token>`). В автономном `pokerdesk.exe serve` токен сессии по умолчанию отключён (защита `Host`/`Origin`/`Referer`/`Sec-Fetch-Site` остаётся активной). При работе оффлайн через `pokerdesk.dll` (раздел 3.2) токен не нужен.

- `GET /api/stats/catalog` — список всех встроенных и кастомных статов (с их `group`) + полный список из **82** числовых полей `numeric_fields`.
- `GET /api/stats/def/{stat_id}` (`?popup_id=`) — точное определение любого встроенного, кастомного или H2N3 стата (`kind`, `scope`, `value_mode`, `opp`/`act` AST, `formula`, `referenced_stat_ids`, `custom_spec`).
- `GET /api/stats/custom` — список сохранённых кастомных статов из `config.sqlite`.
- `GET /api/popups` и `GET /api/popups/{id}/stats?q=&page_id=&limit=200` — поиск любых статов и формул внутри импортированных H2N3-попапов (`MyPopup` и др., 7k–100k+ статов).
- `POST /api/stats/by-player` — **пагинированный расчёт любых статов/формул из каталога или H2N3-попапа по игрокам базы** (`{ "popup_id": 1, "stat_ids": ["h2n_e_360860919"], "min_hands": 500, "limit": 200, "offset": 0 }`; поле `next_offset` **опускается** в JSON при окончании страниц — проверяйте `resp.get("next_offset") is not None`). Потребление RAM растёт пропорционально произведению **`число оцениваемых игроков × число запрошенных статов`**: если рабочие аккумуляторы превышают `512 MiB`, движок автоматически переходит к ограниченным multi-batch проходам по группам игроков и объединяет результаты, а сервер оценивает и сортирует весь отфильтрованный пул до нарезки `offset..offset+limit` (одно уменьшение `limit` урезает только JSON-ответ, поэтому для баз `100M+` разбивайте `player_ids` / группы `stat_ids` явно). Исключение: если запрошены только сводные статы из подмножества `HANDS` / `BB_PER_100` / `EV_BB_PER_100` без фильтров, кроме `min_hands`, и без явного списка `player_ids`, сервер читает готовые агрегаты из `meta.sqlite::player_summary` с пагинацией на уровне SQLite без прохода по сегментам. Идеально для сегментации игроков по кластерам (`CL_6max` и т.п.) и последующего создания когорт через `POST /api/cohorts`.
- `POST /api/research/compare` — расчёт и сохранение матрицы сравнения когорт/игроков с поддержкой `popup_id` для статов из H2N3-попапов (`save: true`).
- `POST /api/stats/preview` — **проверка стата на живой базе** без сохранения (возвращает значение, `actions / opportunities`, `ev_from_node` и реальные примеры `action_hands` и `miss_hands`).
- `POST /api/stats/custom` — валидация и сохранение стата в общий `%LOCALAPPDATA%\Hand2Note 5\config.sqlite` (сразу становится доступен во всех базах, попапах и в `pokerdesk.dll`).
- `POST /api/popups/add-stat` — вставка сохранённого стата в новый попап (`new_popup_name`, по умолчанию `«Мои статы»`) или на выбранную/новую вкладку существующего попапа (`popup_id`, `page_id` / `new_page_title`, `stat_id`, `label`, `metric`).
- `DELETE /api/stats/custom/{stat_id}` — удаление кастомного стата.

> **Совместимость с `pokerdesk.dll` (Python FFI):** функции `pd_eval_stats_json` и `pd_inspect_cell_json` автоматически подхватывают кастомные статы из `%LOCALAPPDATA%\Hand2Note 5\config.sqlite` (строго read-only). Для нестандартного расположения конфига можно передать `"config_path": "<path/to/config.sqlite>"` прямо в JSON-запросе.

#### Пример A: обычный стат (`kind: "plain"`) — Флоп CBet в 3BP IP сайзингом 25–40%
```json
POST /api/stats/custom
{
  "stat_id": "CUSTOM_CBET_F_3BP_IP_SMALL",
  "name": "CBet Flop 3BP IP (25-40%)",
  "kind": "plain",
  "group": "Custom",
  "plain": {
    "description": "CBet Flop 3BP IP (25-40%)",
    "scope": "Flop",
    "pot_types": ["3bp"],
    "ip_mode": "ip",
    "players_mode": "hu",
    "is_pfa": true,
    "line_dsl": "O1.x",
    "line_anchor": "Suffix",
    "cross_street": false,
    "field_comparisons": ["eff_stack >= 40"],
    "action_kinds": ["bet"],
    "sizing_basis": "amount_to_pot",
    "min_size_bp": 2500,
    "max_size_bp": 4000,
    "only_allin": false,
    "exclude_allin": false
  }
}
```

**Допустимые поля `plain`:**
- `scope`: `"Hand"`, `"Preflop"`, `"Flop"`, `"Turn"`, `"River"`, `"Postflop"`, `"AnyStreet"` (или `"AnyDecision"`).
- `positions` / `villain_positions` / `opener_positions` / `aggressor_positions`: массивы канонических позиций (`"EP"`, `"EP1"`, `"EP2"`, `"MP"`, `"LJ"`, `"HJ"`, `"CO"`, `"BTN"`, `"SB"`, `"BB"`; алиасы парсера: `"EP"→Ep`, `"EP1"`/`"UTG"→Utg`, `"EP2"`/`"UTG+1"→Utg1`, `"MP"`/`"UTG+2"→Utg2`, `"LJ"`/`"MP1"→Lj`, `"HJ"`/`"MP2"→Hj`, `"BTN"`/`"BU"→Btn`). На столах меньше 10-max ранние позиции сдвигаются слева (например, на 9-max первые места — `EP1`, `EP2`; на 8-max — `EP2`, `MP`; на 7-max — `MP`, `LJ`).
- `pot_types`: `"Limp"`, `"Srp"`, `"Iso"`, `"3bp"`, `"4bp"`.
- `ip_mode`: `"any"`, `"ip"`, `"oop"`, `"mid"`.
- `players_mode`: `"any"`, `"hu"`, `"multiway"`.
- Булевы предикаты (`true` / `false` / `null`): `is_pfa`, `unopened` (банк не открыт до хода Hero), `open_first_in`, `aggr_is_pfa`, `facing_allin`, `raise_available` (включая олл-ин), `raise_nonallin_available`, `has_hole_cards`.
- `hero_prev_on_street`: `"any"`, `"empty"`, `"check"`, `"empty_or_check"`, `"has_bet_or_raise"`, `"has_call"`, `"non_empty"`.
- `game_format`: `"any"`, `"cash"`, `"mtt"`, `"pko"`.
- `line_dsl`: последовательность шагов до решения, разделённых пробелом (допустимо `->`). Актёры: `H` (Hero), `O1`, `O2`, `O` (любой оппонент), `*`/`ANY` (любой), `PFA`. Действия: `x` (чек), `b` (бет), `c` (колл), `r` (рейз), `a` (ставка или рейз), `a[!]`/`allin` (олл-ин), `f` (фолд). Например: `"O1.x"`, `"O1.r H.c"`, или сквозная линия по нескольким улицам `"pre:O1.r pre:H.c flop:H.x flop:O1.b"` при `cross_street: true`.
- `line_street`: `"pre"`, `"flop"`, `"turn"`, `"river"` — если вся линия целиком относится к одной предыдущей улице (например, `"line_street": "pre"` с `line_dsl: "H.r O1.c"` для стата на флопе).
- `line_anchor`: `"Suffix"` (по умолчанию — прямо перед решением), `"Contains"` (подряд в линии), `"Prefix"` (начало улицы), `"Exact"` (вся линия), `"Subsequence"` (с пропусками), `"ExactThenOppCalls"`.
- `board_textures` + `board_textures_mode` (`"all"` по умолчанию / `"any"`) + `exclude_board_textures`: текстуры доски (`"monotone"`, `"two_tone"`, `"rainbow"`, `"paired"`, `"trips"`, `"ace_high"`, `"king_high"`, `"queen_high"`, `"jt_high"`, `"low"`, `"broadway_2plus"`, `"connected"`, `"scattered"`, `"turn_overcard"`, `"turn_flush_complete"`, `"river_flush_complete"`, а также позитивные виртуальные теги без отрицаний: `"unpaired"`, `"not_monotone"`, `"no_flush_draw"`, `"no_straight_draw"`, `"turn_blank"`, `"river_blank"`). При режиме `"all"` (по умолчанию) теги из одной взаимоисключающей оси (`ace_high`/`king_high`/`queen_high`/`jt_high`/`low` или `monotone`/`two_tone`/`rainbow`) автоматически объединяются через `OR`, а разные оси — через `AND`.
- `hand_classes` + `hand_classes_mode` (`"any"` по умолчанию / `"all"`) + `exclude_hand_classes`: классы рук и дро на постфлопе (`"air"`, `"weak_pair"`, `"top_pair"`, `"overpair"`, `"two_pair"`, `"set"`, `"straight"`, `"flush"`, `"full_house"`, `"flush_draw"`, `"oesd"`, `"gutshot"`, категории `"draw"`, `"weak"`, `"medium"`, `"strong"`, `"monster"`).
- `combo_ranges` / `exclude_combo_ranges`: массивы 169-комбо диапазонов (`["AA", "KK", "ATs+", "77-JJ", "A2s-A5s", "T9s-65s"]`).
- `field_comparisons`: массив выражений `"<field> <op> <value>"` (или арифметика по двум полям, `>=`, `<=`, `>`, `<`, `==`, `!=`) над любым из **82** канонических полей из `GET /api/stats/catalog` (`eff_stack`, `own_stack`, `pairwise_stack`, `spr`, `facing_effective_bet_bb`, `size_to_pot_bp`, `hand_class`, `combo_169`, `bounty_units`, `time_ms`, `ev_from_node_bb`, `net_bb` и др.).
- `action_kinds`: `"fold"`, `"check"`, `"call"`, `"bet"`, `"raise"`, `"bet_or_raise"`, `"allin"`.
- `sizing_basis`: `"amount_to_pot"` (10 000 bp = 100% пота), `"amount_to_initial_pot"`, `"amount_to_prev_action"`, `"pl_pot_pct"`, `"in_bb"`.
- `min_size_bp` / `max_size_bp` и `size_ranges_bp` (`[{"min_bp": 0, "max_bp": 4000, "basis": "amount_to_pot"}, {"min_bp": 10000}]`): полуоткрытые интервалы `[min, max)` в базисных пунктах без float-погрешности.

**5 готовых рецептов `plain` под ключевые споты:**
1. **RFI CO:** `{"scope":"Preflop","positions":["CO"],"unopened":true,"raise_available":true,"action_kinds":["raise"]}`
2. **3-Bet BTN vs CO Open:** `{"scope":"Preflop","positions":["BTN"],"opener_positions":["CO"],"line_dsl":"O1.r","line_anchor":"Suffix","field_comparisons":["n_bets == 1"],"raise_available":true,"action_kinds":["raise"]}`
3. **Fold vs Flop CBet OOP:** `{"scope":"Flop","ip_mode":"oop","is_pfa":false,"line_dsl":"PFA.b","line_anchor":"Suffix","action_kinds":["fold"]}`
4. **Flop Check-Raise vs PFR:** `{"scope":"Flop","ip_mode":"oop","is_pfa":false,"line_dsl":"H.x PFA.b","line_anchor":"Suffix","raise_available":true,"action_kinds":["raise"]}`
5. **River Overbet (≥120% pot):** `{"scope":"River","action_kinds":["bet"],"sizing_basis":"amount_to_pot","min_size_bp":12000}`

#### Пример B: формульный стат (`kind: "expression"`)
```json
POST /api/stats/custom
{
  "stat_id": "CUSTOM_AGGR_RATIO",
  "name": "PFR / VPIP Ratio",
  "kind": "expression",
  "group": "Custom",
  "expression": {
    "formula": "100 * value(PFR) / value(VPIP)"
  }
}
```

#### Обязательная верификация нового стата перед сдачей
1. Вызови `POST /api/stats/preview` на реальной базе.
2. Проверь 5–10 рук из `action_hands` и 5–10 рук из `miss_hands` (нет ли ложных срабатываний на олл-инах, сайдпотах или чужой игре).
3. Только после проверки сохраняй через `POST /api/stats/custom`.

---

## 4. Как писать и сохранять Python-ресерчи

Любой Python-скрипт читает `.pddb` напрямую через `pokerdesk.dll` (zero-copy `mmap`, десятки–сотни тысяч рук/с) и сохраняет отчёт через `db.save_research_run(...)`:
- при запуске **из работающего приложения/сервера (`POST /api/research/run-script`)** сервер передаёт `POKERDESK_READ_ONLY=1`, `POKERDESK_EXECUTION_ID` и `POKERDESK_RUN_OUTPUT_DIR`: `PokerDesk(args.db, dll_path=args.dll)` автоматически открывает базу **read-only** (не конфликтуя с `.write.lock` живого приложения), а `db.save_research_run(...)` атомарно кладёт JSON результата в изолированный каталог запуска, откуда сервер сразу переносит отчёт в `meta.sqlite::research_runs`;
- при запуске **автономно в CLI** (когда приложение закрыто, либо только чтение через `read_only=True`): используйте `read_only=None` (read-only для `POKERDESK_READ_ONLY=1` и write для локального CLI без активного окна) или явный `--read-only`.

Сохранённый отчёт появляется во вкладке **`Ресерчи → Отчёты и скрипты`** с графиками и 1-кликом до списка раздач в реплеере.

### 4.1 Минимальный шаблон скрипта (совместим и с UI `run-script`, и с CLI)

```python
#!/usr/bin/env python3
import argparse, os, sys
from pathlib import Path

GAME_CODES = {"nlh": 0, "plo4": 1, "plo5": 2, "plo6": 3, "shortdeck": 4}

def _ensure_sdk_on_path(sdk_dir_arg: str = "", dll_arg: str = "") -> None:
    import importlib.util
    explicit = sdk_dir_arg or os.environ.get("POKERDESK_SDK", "")
    if explicit and Path(explicit).joinpath("pokerdesk.py").is_file():
        explicit_str = str(Path(explicit).resolve())
        if explicit_str in sys.path:
            sys.path.remove(explicit_str)
        sys.path.insert(0, explicit_str)
        return
    dll_src = dll_arg or os.environ.get("POKERDESK_DLL", "")
    if dll_src:
        for p in Path(dll_src).resolve().parents[:3]:
            cand = p / "bindings" / "python"
            if cand.joinpath("pokerdesk.py").is_file():
                cand_str = str(cand)
                if cand_str in sys.path:
                    sys.path.remove(cand_str)
                sys.path.insert(0, cand_str)
                return
    if importlib.util.find_spec("pokerdesk") is not None:
        return
    here = Path(__file__).resolve()
    candidates = [str(p / "bindings" / "python") for p in here.parents[:4]]
    local_app = os.environ.get("LOCALAPPDATA", "")
    if local_app:
        candidates.append(str(Path(local_app) / "Programs" / "Bulochka-h5" / "bindings" / "python"))
        candidates.append(str(Path(local_app) / "Programs" / "Hand2Note 5" / "bindings" / "python"))
    for cand in candidates:
        if cand and Path(cand).joinpath("pokerdesk.py").is_file():
            if cand not in sys.path:
                sys.path.insert(0, cand)
            return

def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=os.environ.get("POKERDESK_DB", ""))
    ap.add_argument("--dll", default=os.environ.get("POKERDESK_DLL"))
    ap.add_argument("--sdk-dir", default="")
    ap.add_argument("--game", default="nlh", choices=sorted(GAME_CODES))
    ap.add_argument("--read-only", action="store_true", help="Open .pddb strictly read-only (default follows POKERDESK_READ_ONLY)")
    args = ap.parse_args()

    _ensure_sdk_on_path(args.sdk_dir, args.dll or "")
    from pokerdesk import PokerDesk

    game_code = GAME_CODES[args.game]
    ro_flag = True if args.read_only else None  # `None` автоматически уважает POKERDESK_READ_ONLY=1 внутри UI/сервера

    with PokerDesk(args.db, read_only=ro_flag, dll_path=args.dll) as db:
        scanned_hands = 0
        sample_uids = []
        stack_n = 0
        stack_sum = 0.0
        stack_min = None
        stack_max = None

        # 1A) Быстрый bounded-RAM проход по ЦЕЛЫМ раздачам (hand + ВСЕ игроки за столом + events)
        #     `player_id != 0` включает CSR fast-path (`PdHandBatchItemV2`, сканирует только сегменты и блоки игрока).
        def on_hands(items_ptr, count):
            nonlocal scanned_hands, stack_n, stack_sum, stack_min, stack_max
            scanned_hands += count
            for i in range(count):
                h = items_ptr[i].hand.contents
                if len(sample_uids) < 20:
                    sample_uids.append(int(h.hand_uid))
                if h.bb_units > 0:
                    for j in range(items_ptr[i].player_count):
                        pj = items_ptr[i].players[j]
                        st_bb = pj.starting_stack / float(h.bb_units)
                        stack_n += 1
                        stack_sum += st_bb
                        stack_min = st_bb if stack_min is None or st_bb < stack_min else stack_min
                        stack_max = st_bb if stack_max is None or st_bb > stack_max else stack_max
            return False  # True = досрочная остановка

        db.scan_hands_raw(on_hands, game_type=game_code, min_players=2, batch_size=256, player_id=0)
        mean_bb = (stack_sum / stack_n) if stack_n else None

        # 2) Собрать payload и сохранить результат (через staging в run-script или напрямую в standalone CLI)
        payload = {
            "rows": [
                {
                    "name": f"Просканировано раздач ({args.game.upper()})",
                    "count": scanned_hands,
                    "stack_n": stack_n,
                    "mean_starting_stack_bb": mean_bb,
                    "min_starting_stack_bb": stack_min,
                    "max_starting_stack_bb": stack_max,
                    "ev_from_node_bb_mean": None,
                    "sample_hand_uids": sample_uids,
                }
            ]
        }
        staging_dir = os.environ.get("POKERDESK_RUN_OUTPUT_DIR", "").strip()
        effective_ro = bool(
            args.read_only
            or os.environ.get("POKERDESK_READ_ONLY", "").strip().lower() in ("1", "true", "yes")
        )
        if effective_ro and not staging_dir:
            print(f"SAVED_RUN_ID=None STAGED=False READ_ONLY=True SCANNED={scanned_hands}")
        else:
            saved = db.save_research_run(
                title=f"Мой ресерч · {args.game.upper()}",
                kind="table",  # "dashboard" | "distribution" | "spot_map" | "subjects_compare" | "table"
                payload=payload,
                params={"game": args.game},
                script_path=__file__,
            )
            print(f"SAVED_RUN_ID={saved.get('run_id', saved.get('id'))} STAGED={bool(saved.get('staged'))} SCANNED={scanned_hands}")

if __name__ == "__main__":
    main()
```

### 4.2 Как запускать скрипт (активная БД через UI vs автономный CLI)

Нужен **Python 3.10+**. Важно не путать режим запуска при открытом окне `Bulochka-h5` и автономный CLI:

- **Сценарий A — активная база открыта в UI (`POST /api/research/run-script`):**
  `Ресерчи` → `Отчёты и скрипты` → **`+ Скрипт`** → **`Выбрать .py…`** → аргументы (например `--game nlh`) → **`Запустить`**.
  Сервер сам задаёт `PYTHONPATH`, `POKERDESK_DB`, `POKERDESK_DLL`, `POKERDESK_READ_ONLY=1`, `POKERDESK_EXECUTION_ID` и `POKERDESK_RUN_OUTPUT_DIR`. При `read_only=None` скрипт читает `.pddb` без конфликта с `.write.lock` и сохраняет отчёт в `new_runs` автоматически.
  > Не передавайте `read_only=False` в скрипт, запускаемый против базы, которая уже открыта сервером/десктоп-приложением на запись — движок честно вернёт ошибку блокировки `.write.lock` (`CONFLICT` / LockHeld).
- **Сценарий B — автономный запуск из PowerShell (когда приложение НЕ держит эту `.pddb` на запись):**
  ```powershell
  $env:PYTHONPATH = "$env:LOCALAPPDATA\Programs\Bulochka-h5\bindings\python"
  # Запись напрямую в meta.sqlite (приложение закрыто):
  python my_research.py --db D:\Hand2Note5\my_base.pddb --dll "$env:LOCALAPPDATA\Programs\Bulochka-h5\pokerdesk.dll" --game nlh
  # Или строгое чтение даже при параллельном сервере (без записи в meta.sqlite):
  python my_research.py --db D:\Hand2Note5\my_base.pddb --dll "$env:LOCALAPPDATA\Programs\Bulochka-h5\pokerdesk.dll" --read-only
  ```
- **Сценарий C — встроенный CLI (`pokerdesk.exe script-run`):**
  ```powershell
  .\target\release\pokerdesk.exe script-run D:\Hand2Note5\my_base.pddb my_research.py -- --game nlh
  ```

### 4.3 Контракты `payload` для всех 5 визуализаторов UI

#### 0) `kind="dashboard"` — Свободная модульная 12-колоночная сетка (РЕКОМЕНДУЕТСЯ ДЛЯ ВСЕХ СЛОЖНЫХ РЕСЕРЧЕЙ!)

Позволяет класть в один отчёт **сколько угодно отдельных блоков рядом друг с другом** в 12-колоночной сетке (`span: 3..12` — например, таблицу `4×5` с `span: 5` рядом с матрицей `6×9` с `span: 7`, или `6+6`, или `4+4+4`, или `12`), опционально разбивать отчёт на внутренние вкладки `tabs`, и у каждого блока есть 1-клик разворот на всю ширину.

**7 доступных типов блоков (`block.type`):**
- `kpi` — полоса KPI-карточек (`items: [{ label, value, sub, tone, segments?, sample_hand_uids? }]`).
- `matrix` (или `spot_map`) — компактная покерная таблица/матрица с группами колонок `col_groups`, выделенной базовой строкой `baseline_row_id` (`kind: "baseline"`), вынесенным столбцом `n` на строках, умной подсветкой (`heat: "delta" | "ev" | "rate" | "fold" | "call" | "raise" | "check" | "allin" | "none"`), и 1-кликом в раздачи.
- `stacked_bars` — 100% покерные стековые полосы (`RFI / Limp / Fold` или `Fold / Call / Raise`), где **каждый цветной сегмент кликабелен в свои раздачи**.
- `bars` — горизонтальные сравнительные бары с пунктирной линией эталона `baseline_value`.
- `distribution` — dual-metric график (`Доля выборки` + `EV от нуля`).
- `callout` — блок выводов и методологии (`tone: "gold" | "info" | "warn"`, `items: [{ label, text, tone? }]`).
- `range_13x13` — встроенная матрица карманных рук `13×13`.

**Тона (`tone` — строго из единой палитры Bulochka-h5):** `"gold"`, `"good"`, `"bad"`, `"info"`, `"warn"`, `"fold"`, `"check"`, `"call"`, `"raise"`, `"allin"`, `"neutral"`.

```json
{
  "subtitle": "Короткий срез: дисциплина, выборка и фильтры",
  "meta_tags": ["NLH 3-max+", "n = 27 917", "Ветки 100%"],
  "blocks": [
    {
      "id": "kpi", "type": "kpi", "span": 12,
      "items": [
        {
          "label": "База (F / C / R)", "value": "45.5 / 42.4 / 12.1%", "tone": "gold",
          "segments": [
            { "label": "Fold", "pct": 45.5, "tone": "fold" },
            { "label": "Call", "pct": 42.4, "tone": "call" },
            { "label": "Raise", "pct": 12.1, "tone": "raise" }
          ]
        }
      ]
    },
    {
      "id": "tbl_left", "type": "matrix", "title": "Блок 4×5 слева", "span": 5, "compact": true,
      "row_header": "Срез", "baseline_row_id": "total",
      "rows": [{ "id": "total", "label": "ВСЕГО", "n": 1000, "kind": "baseline" }],
      "cols": [
        { "id": "fold", "label": "Fold %", "format": "pct", "heat": "delta", "heat_invert": true },
        { "id": "ev", "label": "EV Call", "format": "ev", "heat": "ev", "group_start": true }
      ],
      "cells": {
        "total::fold": { "actions": 455, "opps": 1000, "value": 45.5, "display": "45.5%", "sample_hand_uids": [101] },
        "total::ev": { "actions": 424, "opps": 424, "value": 11.87, "display": "+11.87 bb", "sample_hand_uids": [101] }
      }
    },
    {
      "id": "tbl_right", "type": "matrix", "title": "Блок 6×9 рядом справа", "span": 7, "compact": true,
      "col_groups": [
        { "label": "Группа A", "span": 3, "tone": "raise" },
        { "label": "Группа B", "span": 2, "tone": "good" }
      ],
      "rows": [], "cols": [], "cells": {}
    }
  ]
}
```
> Совет: используйте схему `kind="dashboard"` с `span: 3..12` и `sample_hand_uids` (до 30–50 `hand_uid` на ячейку) — в UI каждая строка и сегмент открывают список раздач в 1 клик.

#### 1) `kind="distribution"` (KPI + горизонтальный график Доля / EV от нуля + компактная таблица)
```json
{
  "game_type": "nlh",
  "game_label": "NLH",
  "hands_scanned": 40218,
  "total_flop_bets": 1364,
  "summary": {
    "total_events": 1364,
    "hands_scanned": 40218,
    "game_label": "NLH",
    "weighted_ev_from_node_bb": 4.56,
    "ev_from_node_bb_sum": 6220.4,
    "weighted_mean_size_pct": 54.2,
    "best_bucket_label": "60–90%",
    "best_bucket_ev_bb": 6.42,
    "best_bucket_n": 245
  },
  "buckets": [
    {
      "label": "25–40%",
      "count": 480,
      "share_pct": 35.2,
      "share_display": "35.2%",
      "mean_size_pct": 32.8,
      "ev_from_node_bb_mean": 3.85,
      "ev_from_node_bb_sum": 1848.0,
      "ev_from_node_bb_min": -100.0,
      "ev_from_node_bb_max": 120.5,
      "ev_from_node_bb_sigma": 14.2,
      "net_bb_mean": 1.12,
      "net_bb_sum": 537.6,
      "sample_hand_uids": [101, 205, 318]
    }
  ]
}
```
> Привязка `sample_hand_uids` (до 30–50 реальных `hand_uid`) делает каждую строку графика и таблицы кликабельной прямо в просмотрщик раздач со списком рук.

#### 2) `kind="spot_map"` (матрица Спот × Метрика с итогами по строкам и столбцам)
```json
{
  "rows": [{ "id": "btn_vs_bb", "label": "BTN vs BB" }],
  "cols": [{ "id": "cbet_f", "label": "CBet F" }],
  "cells": {
    "btn_vs_bb::cbet_f": {
      "stat_id": "CBET_FLOP",
      "actions": 120,
      "opps": 180,
      "value": 66.7,
      "display": "66.7",
      "ev_from_node_bb_mean": 3.4,
      "sample_hand_uids": [101, 205]
    }
  },
  "row_summaries": { "btn_vs_bb": { "n": 1, "mean": 66.7, "std_dev": 0.0 } },
  "col_summaries": { "cbet_f": { "n": 1, "mean": 66.7, "min": 66.7, "max": 66.7, "std_dev": 0.0 } }
}
```

#### 3) `kind="subjects_compare"` (сравнение игроков / когорт / алиасов против эталона)
```json
{
  "reference_subject_id": "pool",
  "subjects": [["pool", "Пул NLH"], ["regs", "Реги VPIP 20–30"]],
  "rows": [
    {
      "stat_id": "CBET_FLOP_IP",
      "label": "CBet Flop IP",
      "by_subject": {
        "pool": { "actions": 500, "opps": 800, "value": 62.5, "display": "62.5", "sample_hand_uids": [101] },
        "regs": { "actions": 210, "opps": 300, "value": 70.0, "display": "70.0", "sample_hand_uids": [205] }
      },
      "deltas_vs_reference": { "regs": 7.5 },
      "summary": { "n": 2, "mean": 66.25, "min": 62.5, "max": 70.0, "std_dev": 3.75 }
    }
  ]
}
```

#### 4) `kind="table"` (произвольная таблица)
```json
{
  "rows": [
    { "name": "CO vs BTN 3BP", "count": 412, "ev_from_node_bb_mean": -1.42, "sample_hand_uids": [55, 89] }
  ]
}
```

### 4.4 Raw `player.position` vs `canonical_position` / `canonical_position_name`

В бинарной записи `PlayerHandRec.position` хранится **сырой (raw) позиционный код** на момент парсинга от первой не-блайнд позиции (`POS_UTG = 3`, `POS_UTG1 = 4`, `POS_UTG2 = 5`, `POS_LJ = 6`, `POS_HJ = 7`, `POS_CO = 8`, `POS_BTN = 9`, `POS_SB = 1`, `POS_BB = 2`, `POS_EP = 11`). На неполных 7-max / 8-max столах или при мёртвом SB позиции «отрезаются слева от BTN», поэтому без нормализации `raw_position = POS_UTG (3)` на 7-max фактически означает **MP**, а на 8-max — **EP2**!

Для точного перевода всегда используйте встроенную функцию SDK `canonical_position(...)` / `canonical_position_name(...)` (`pokerdesk.dll::pd_canonical_position`):

```python
from pokerdesk import (
    HAND_FLAG_HAS_DEAD_SB, POS_LJ, POS_UTG, POS_UTG1, POS_UTG2,
    canonical_position_name,
)

# Примеры (передавайте реальные player.position, hand.n_players, player.preflop_flags, hand.flags):
assert canonical_position_name(POS_UTG, 9) == "EP1"     # 9-max: EP1, EP2, MP, LJ, HJ, CO, BTN, SB, BB
assert canonical_position_name(POS_UTG1, 9) == "EP2"
assert canonical_position_name(POS_UTG, 8) == "EP2"     # 8-max: 1-й не-блайнд seat = EP2, 2-й = MP
assert canonical_position_name(POS_UTG1, 8) == "MP"
assert canonical_position_name(POS_UTG, 7) == "MP"      # 7-max: 1-й не-блайнд seat = MP, далее LJ, HJ, CO
assert canonical_position_name(POS_LJ, 6) == "LJ"       # 6-max: 1-й не-блайнд seat = LJ, далее HJ, CO, BTN, SB, BB
assert canonical_position_name(POS_UTG2, 6) == "MP"     # произвольный сырой POS_UTG2 сохраняет MP

# Dead SB (нет живого SB -> на 1 не-блайнд позицию больше, чем при обычном столе того же n_players!):
assert canonical_position_name(POS_UTG, 6, 0, HAND_FLAG_HAS_DEAD_SB) == "MP"
assert canonical_position_name(POS_UTG, 7, 0, HAND_FLAG_HAS_DEAD_SB) == "EP2"
```

### 4.5 Четыре проверяемых рецепта (исполняются на реальной `.pddb`)

Ниже 4 готовых сценария под реальные методы `PokerDesk` SDK (`bindings/python/pokerdesk.py`).

#### Рецепт 1 — Исследование активной базы (чтение + сохранение через `run-script`)
```python
import os
from pokerdesk import PokerDesk, canonical_position_name

# При запуске из UI /api/research/run-script POKERDESK_READ_ONLY=1 выставлен автоматически.
with PokerDesk(os.environ["POKERDESK_DB"], dll_path=os.environ.get("POKERDESK_DLL")) as db:
    by_pos: dict[str, list] = {}
    sample_uids: dict[str, list[int]] = {}

    def on_batch(items_ptr, count: int) -> bool:
        for i in range(count):
            hand = items_ptr[i].hand.contents
            bb = hand.bb_units or 1
            for j in range(items_ptr[i].player_count):
                p = items_ptr[i].players[j]
                pos = canonical_position_name(p.position, hand.n_players, p.preflop_flags, hand.flags)
                net_bb = p.net_units / float(bb)
                acc = by_pos.get(pos)
                if acc is None:
                    by_pos[pos] = [1, net_bb]
                else:
                    acc[0] += 1
                    acc[1] += net_bb
                uids = sample_uids.setdefault(pos, [])
                if len(uids) < 10:
                    uids.append(int(hand.hand_uid))
        return False

    db.scan_hands_raw(on_batch, batch_size=256)
    rows = []
    for pos, (cnt, sum_bb) in sorted(by_pos.items()):
        rows.append({
            "name": pos,
            "count": cnt,
            "mean_net_bb": round(sum_bb / cnt, 2) if cnt > 0 else None,
            "sample_hand_uids": sample_uids.get(pos, []),
        })
    db.save_research_run(title="Рецепт 1 · Профит по каноническим позициям", kind="table", payload={"rows": rows})
```

#### Рецепт 2 — Проверка нового кастомного стата (доля + положительные/отрицательные UID)
```python
import os
from pokerdesk import PokerDesk

with PokerDesk(os.environ["POKERDESK_DB"], read_only=True, dll_path=os.environ.get("POKERDESK_DLL")) as db:
    players = db.list_players(limit=1)
    assert players, "В контрольной базе нет игроков"
    pid = players[0]["player_id"]
    prev = db.preview_stat(
        kind="plain",
        plain={
            "description": "RFI Check",
            "scope": "Preflop",
            "unopened": True,
            "raise_available": True,
            "action_kinds": ["raise"],
        },
        player_id=pid,
        query={"game_types": ["Nlh"]},
        sample_limit=5,
    )
    st = prev["stat"]
    print(f"actions={st['actions']} opps={st['opps']} value={st['value']}")
    # Для приёмки сверяйте выдачу не только по `get_hand()`, но и с заранее размеченным
    # независимым эталоном множеств Action / Miss / Excluded (обе разности `A - B` и `B - A`):
    for item in prev.get("action_hands", [])[:2]:
        hand = db.get_hand(int(item["hand_uid"]))
        assert hand["hand_uid"] == int(item["hand_uid"])
    for item in prev.get("miss_hands", [])[:2]:
        hand = db.get_hand(int(item["hand_uid"]))
        assert hand["hand_uid"] == int(item["hand_uid"])
```

#### Рецепт 3 — Проверка Антифрод-профиля (фильтры, нулевая дисперсия `σ = 0`, доказательные руки)
```python
import json, os, tempfile
from pokerdesk import PokerDesk

profile = {
    "id": "recipe-check",
    "label": "Recipe Check",
    "minHands": 1,
    "values": {"vpip": "VPIP", "pfr": "PFR"},
    "layers": {
        "reduce": [{"id": "vpip_range", "valueKey": "vpip", "op": ">=", "value": 0.0}],
        "prove": [{"id": "pfr_check", "valueKey": "pfr", "op": ">=", "value": 0.0}],
        "veto": [],
    },
}
with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False, encoding="utf-8") as tf:
    json.dump(profile, tf)
    profile_path = tf.name

try:
    with PokerDesk(os.environ["POKERDESK_DB"], read_only=True, dll_path=os.environ.get("POKERDESK_DLL")) as db:
        rep = db.run_antifraud(profile_path, min_hands=1)
        for axis_key, summary in rep.get("axis_summaries", {}).items():
            std_dev = summary.get("std_dev")
            flag = " [ZERO_VARIANCE std_dev=0 -> —]" if std_dev == 0.0 else ""
            print(f"axis={axis_key} n={summary['n']} mean={summary['mean']} std_dev={std_dev}{flag}")
        for row in rep.get("rows", [])[:3]:
            for uid in row.get("evidence_hand_uids", [])[:2]:
                h = db.get_hand(int(uid))
                assert h["hand_uid"] == int(uid)
finally:
    os.unlink(profile_path)
```

#### Рецепт 4 — Диагностика импортированного H2N-стата (отсутствующее определение vs `opps == 0`)
```python
import os

# Разделяем две разные ситуации при работе с импортированными H2N3-попапами:
# 1) GET /api/stats/def/{stat_id}?popup_id=... -> HTTP 404 означает отсутствие определения самого {stat_id} в реестре;
#    HTTP 200 возвращает id, referenced_stat_ids и опциональное поле warnings (опускается в JSON, если пустое — читайте resp.get("warnings") or [];
#    компилятор H2N3 может регистрировать заглушки, поэтому сам статус 200 не гарантирует наличие всех вложенных зависимостей — проверяйте warnings и eval_stats).
# 2) В оффлайн Python SDK сравниваем eval_stats для известного и несуществующего ID:
from pokerdesk import PokerDesk, PokerDeskError

with PokerDesk(os.environ["POKERDESK_DB"], read_only=True, dll_path=os.environ.get("POKERDESK_DLL")) as db:
    players = db.list_players(limit=1)
    assert players, "В контрольной базе нет игроков"
    pid = players[0]["player_id"]
    popups = db.list_popups()
    popup_id = popups[0]["popup_id"] if popups else None
    defined_ids = {s["id"] for s in db.stats_catalog(popup_id=popup_id).get("stats", [])}
    for sid in ("VPIP", "MISSING_STAT_XYZ"):
        if sid not in defined_ids:
            print(f"{sid}: DEFINITION_MISSING (отсутствует в каталоге/попапе)")
            continue
        try:
            res = db.eval_stats([sid], player_id=pid, popup_id=popup_id)
            st = res[sid]
        except PokerDeskError as exc:
            print(f"{sid}: ERROR ({exc})")
            continue
        if st.get("missing_dep"):
            print(f"{sid}: MISSING_DEPENDENCY (missing_dep=True, value=None/'--')")
        elif st.get("value") is not None:
            print(f"{sid}: DEFINED_OK (value={st['value']}, {st['actions']}/{st['opps']})")
        else:
            print(f"{sid}: DEFINED_NO_VALUE (opps={st['opps']}, value=None/'--', ops: {st['actions']}/{st['opps']}; empty sample or undefined formula)")
```

---

## 5. Антифрод: кастомизация JSON-профилей и детекторов клонов

Вкладка **`Ресерчи → Антифрод`** содержит два связанных инструмента безопасности:
1. **`Скрининг по профилю (JSON)`** — **100 % настраиваемый** декларативный движок (`Отбор → Подтверждение → Вето`) + пометки аналитика (`Подозрение / На проверке / Снято`).
2. **`Клоны и связи (6 осей)`** — встроенный детектор двойников/мультиакков/софтплея со стартовым набором осей и весов.

> **Важно о прозрачности:** встроенные 6 осей «Клонов и связей» — это базовый пресет для NLH, а не догма. Всё, что нужно заточить под свой рум, лимит, формат (PLO / Spin / PKO / MTT / Cash) или специфическую бот-сетку, настраивается либо через **свой JSON-профиль (5.1)**, либо через **кастомный Python-детектор поверх `pokerdesk.dll` (5.2)**. Ни один инструмент **никогда не ставит авто-ярлык «бот»** — только слои, причины `why` и доказательные руки.

### 5.1 Декларативный JSON-профиль для «Скрининга по профилю»

Агент может собрать любой собственный `.json`-профиль под конкретную гипотезу, рум и дисциплину. Подключается кнопкой **`Файл JSON…`** в `Ресерчи → Антифрод → Скрининг по профилю`.

**Точная схема `AntiFraudProfile` (`crates/pd-antifraud/src/layers.rs`):**
```json
{
  "id": "my-room-rta-v1",
  "label": "Мой профиль: перекос сайзингов и фолдов на ривере",
  "description": "Калиброван под 8-max MTT NLH от 1500 рук",
  "room": "wpn",
  "minHands": 1500,
  "values": {
    "vpip": "VPIP",
    "pfrGap": { "sub": ["VPIP", "PFR"], "label": "VPIP − PFR gap" },
    "rivSmallShare": {
      "share": {
        "bins": ["BF_MTT_RIVSZ_0_25", "BF_MTT_RIVSZ_26_33", "BF_MTT_RIVSZ_34_50", "BF_MTT_RIVSZ_51_75", "BF_MTT_RIVSZ_76_100", "BF_MTT_RIVSZ_101_150", "BF_MTT_RIVSZ_151p"],
        "indices": [0, 1]
      },
      "label": "Доля мелких ставок ривера ≤33%"
    },
    "delayCbet": { "statKey": "Delay CBet", "label": "Delay CBet Turn" },
    "limp": { "statKey": "Limp", "label": "Limp %" }
  },
  "layers": {
    "reduce": [
      { "id": "narrow_gap", "valueKey": "pfrGap", "op": "<=", "value": 8.0 }
    ],
    "prove": [
      {
        "id": "rta_river_signature",
        "all": [
          { "valueKey": "rivSmallShare", "op": ">=", "value": 42.0 },
          { "valueKey": "delayCbet", "op": ">=", "value": 55.0 }
        ]
      }
    ],
    "veto": [
      { "id": "human_limper", "valueKey": "limp", "op": ">=", "value": 6.0 }
    ]
  }
}
```

**Что настраивается в JSON-профиле:**
- `values`: словарь любых вычисляемых осей:
  - `"ключ": "STAT_ID"` или `{ "statKey": "STAT_ID", "label": "..." }` — любой стат из каталога (`GET /api/stats/catalog`) или 94 портретных кубов (`portrait-cubes`);
  - `{ "sub": ["STAT_A", "STAT_B"], "label": "..." }` — разница двух статов;
  - `{ "share": { "bins": [...], "indices": [0, 1] }, "label": "..." }` — доля выбранных корзин от суммы всех корзин (`0..100%`).
- `layers`:
  - `reduce` — **И (AND)**: все обязательные условия должны пройти для отбора кандидата;
  - `prove` — **ИЛИ (OR)** из правил или связок `{ "all": [...] }`: срабатывание хотя бы одной ветки переводит игрока в `На разбор`;
  - `veto` — **ЛЮБОЕ (ANY)**: человеческий контрсигнал снимает кандидата в `Снят вето` (с указанием точного правила).
- Операторы `op`: `"<="`, `"<"`, `">="`, `">"`, `"=="`, `"!="`. Опциональное `"required": false` позволяет правилу не блокировать игрока при отсутствии выборки.
- CLI-прогон и сохранение:
```powershell
.\target\release\pokerdesk.exe antifraud tests\my.pddb --profile path\to\my-profile.json --min-hands 1500 --save
```

### 5.2 Что внутри встроенных 6 осей «Клонов и связей» и как сделать свои

Встроенный движок `crates/pd-antifraud/src/similarity.rs` сравнивает игроков по **6 фиксированным осям** и **4 поведенческим детекторам**:
1. **`pre_stats`** (12 статов): `VPIP`, `PFR`, `RFI`, `3Bet`, `4Bet`, `Fold to 3Bet`, `Call 3Bet`, `Cold Call`, `Limp`, `Squeeze`, `Fold BB to Open`, `Fold SB to Open`.
2. **`pre_ranges`**: частоты действий по матрице 169 стартовых рук `(позиция, комбо)`.
3. **`open_sizes`**: распределение сайзингов опенов по точным целым границам BB (`2.0 / 2.25 / 2.5 / 3.0 / 3.5 / 4.5 / 6.0 bb`).
4. **`post_stats`** (15 статов): `CBet Flop`, `Double Barrel`, `Triple Barrel`, `Fold/Call/Raise vs CBet`, `XR Flop/Turn`, `Donk Flop`, `Delay CBet`, `Probe Turn`, `WTSD`, `W$SD`, `WWSF`, `AFQ`.
5. **`post_sizes`**: распределение постфлоп-сайзингов по точным границам `% пота` (`25 / 35 / 45 / 55 / 67 / 80 / 100 / 130 / 200%`).
6. **`post_by_hand`**: распределение действий × сайзингов по 6 категориям силы руки (`Air / Draw / Weak / Medium / Strong / Monster`).
- **4 детектора связей:** общие столы (`coseat`), смена аккаунта по времени (`temporal_handoff`), перелив H2H (`h2h_transfer_anomaly`), заниженная агрессия H2H (`softplay_signal`).
- **Spin / BLAST-пресет и CSR-режим «1 игрок против всей базы»:**
  - `db.spin_blast_report(player_id, config=...)` (Python SDK) и HTTP `POST /api/antifraud/spin-blast-report` (`{"player_id": ..., "filter": ..., "config": ...}`) строят Spin/BLAST-профиль (1-bb префлоп-корзины `1..=25 bb` для `3max_BTN/SB/BB` и `hu_SB/BB`, энтропия Шеннона по 169 рукам, реконструкция серий по `room_hand_id_num` / `stack_graph` и `cEV/game`).
  - `db.compare_players(pid_a, pid_b, preset="spin_blast")` — сравнение игроков в Spin/BLAST-пресете.
  - `db.detect_behavioral(detector, target_player_id=...)` — быстрый двухпроходный CSR-поиск пар для одного целевого игрока против всей базы (для `coseat` и `chipdump` / `softplay`).

**Если дефолтные 6 осей не подходят под вашу задачу** (например, нужен поиск клонов в PLO4/5, учёт таймингов `ev.time_ms`, свои корзины сайзингов, узкие 3BP/ICM-споты или нестандартные веса осей):
- Агент пишет **Python-скрипт** поверх `bindings/python/pokerdesk.py` (`scan_hands_raw` + `eval_stats` / `player_portrait`), считает любую свою метрику сходства без медиан и сохраняет результат через `db.save_research_run(kind="dashboard", ...)` (с таблицей пар, графиками и `sample_hand_uids` для клика в раздачи).
- Готовый отчёт сразу появляется в **`Ресерчи → Отчёты и скрипты`** и может быть сохранён как общий шаблон (`★ В шаблоны`) для запуска на любой базе.

### 5.3 Готовые формулировки задач для AI-агента (что скопировать агенту)

- **Свой JSON-профиль антифрода:**
  > *«Прочитай `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` (раздел 5.1). Собери JSON-профиль антифрода для базы `<путь.pddb>` под `<рум / формат>`, опираясь на `<твои критерии>`. Проверь профиль через `pokerdesk.exe antifraud` на реальных игроках базы и покажи, кто попал в `review`, а кого сняли `veto`-правила.»*
- **Кастомный поиск клонов / ферм со своими осями:**
  > *«Прочитай `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` (разделы 4 и 5.2). Напиши Python-скрипт поверх `pokerdesk.dll`, который ищет похожих игроков в `<путь.pddb>` по моим осям: `<список спотов, сайзингов, таймингов и весов>`. Сохрани результат через `db.save_research_run(kind="dashboard", ...)` с кликабельными примерами раздач.»*

---

## 6. Быстрая шпаргалка по CLI (`pokerdesk.exe`)

```powershell
# Потоковый импорт (All-in EV всегда включён; --no-raw для экономии диска на 100 ГБ+)
.\target\release\pokerdesk.exe import D:\Hand2Note5\my_base.pddb C:\Poker\HandHistory --threads 4 --no-raw

# Проверка баланса фишек/рейка до цента до импорта
.\target\release\pokerdesk.exe verify-money C:\Poker\HandHistory --threads 4

# Сводка базы и список игроков
.\target\release\pokerdesk.exe info D:\Hand2Note5\my_base.pddb
.\target\release\pokerdesk.exe players D:\Hand2Note5\my_base.pddb --query Hero

# Просмотр раздачи (Plain / Raw / JSON)
.\target\release\pokerdesk.exe hand D:\Hand2Note5\my_base.pddb 110 --plain

# Посчитать 53 базовых встроенных стата (без --stat-ids считается дефолтный набор с RFI) или произвольные ID по игроку
.\target\release\pokerdesk.exe stats D:\Hand2Note5\my_base.pddb --player Hero --stat-ids HANDS,VPIP,PFR,RFI,WTSD,WSD,WWSF,BB_PER_100,EV_BB_PER_100

# Разница двух статов (A minus B) для аудита формул
.\target\release\pokerdesk.exe hands D:\Hand2Note5\my_base.pddb --player Hero --stat VPIP --minus PFR

# Импорт попапа из Hand2Note 3 Config в общий config.sqlite
.\target\release\pokerdesk.exe h2n-import "C:\Program Files\Hand2Note\Config" MyPopup
```

---

## 7. Кастомные попапы, папки ресерчей, отчёт по банкам и автоимпорт (v5.0.26+)

### 7.1 Создание и правка кастомных попапов через HTTP API (`POST /api/popups`, `PUT /api/popups/{id}`)

Агент может собрать попап любого дизайна (объединение ячеек `row_span` / `col_span`, несколько независимых таблиц `panels` с координатами `(x, y)` на одной странице, рамки по каждой стороне, `color_ranges`, вложенные вкладки через `"Группа / Подвкладка"`, встроенные, кастомные и `derived` статы) и записать прямо в общий `config.sqlite`:

```json
POST /api/popups
{
  "name": "My Custom River Popup",
  "pages": [
    {
      "id": "overview",
      "title": "Overview",
      "path": "Postflop / Overview",
      "tab_id": 1,
      "rows": 4,
      "cols": 3,
      "background": "#16191c",
      "cells": [
        {
          "row": 0, "col": 0, "row_span": 1, "col_span": 3,
          "content": { "kind": "text", "text": "Core Summary" },
          "style": { "bg": "#202427", "fg": "#e8b873", "bold": true }
        },
        {
          "row": 1, "col": 0, "row_span": 1, "col_span": 1,
          "content": { "kind": "text", "text": "VPIP" },
          "style": { "bg": "#1a1d20", "fg": "#efebe4" }
        },
        {
          "row": 1, "col": 1, "row_span": 1, "col_span": 2,
          "content": { "kind": "bound_stat", "stat_key": "VPIP" },
          "style": { "bg": "#1a1d20", "fg": "#efebe4" }
        }
      ]
    }
  ]
}
```

- Для ячеек `bound_stat` поддерживается `"display_metric"`: `"frequency_pct"`, `"count"`, `"bb_per_100"`, `"ev_bb_per_100"`, `"ev_bb_per_case"`, `"raw_number"` (неизвестная метрика отклоняется с HTTP 400). Если `display_metric` не задан, для `Expression` / `Mean` статов автоматически используется `"raw_number"`, а для `Count` — `"count"`. Порог `style.min_sample` на формульных статах проверяет минимальный `opps` их базовых зависимостей.
- `GET /api/popups/{id}/raw?slim=1` возвращает редактируемый макет без тяжёлых встроенных H2N3-определений, `POST /api/popups/{id}/duplicate` клонирует попап, а `PUT /api/popups/{id}` обновляет макет на месте, автоматически сбрасывает кеши оценки и сохраняет встроенные `filters` / `expressions` / `sub_popups` оригинальных H2N3-попапов.
- Ответ содержит `{ "popup": ..., "warnings": [...] }` — если в `bound_stat.stat_key` опечатка или стат ещё не зарегистрирован, предупреждение вернётся сразу.
- При экспорте одного попапа (`POST /api/config/export` с `popup_ids: [id]`) все кастомные статы (и их зависимости по формулам), на которые ссылается этот попап, **включаются автоматически** (`auto_include_popup_custom_stats: true` по умолчанию).

### 7.2 Вложенные папки и перенос отчётов (`.pdreport.json`)

- `GET /api/research/folders?scope=presets|runs|spots` — список папок (пути через `/`, корень = `""`).
- `POST /api/research/folders` `{ "scope": "runs", "folder": "Постфлоп/Ривер" }` — создать папку/подпапку.
- `PUT /api/research/folders` `{ "scope": "runs", "old_folder": "Постфлоп/Ривер", "new_folder": "Постфлоп/Овербеты", "expected_db_uuid": "<optional>" }` — каскадное переименование (`409 Conflict` при несовпадении `expected_db_uuid` для DB-привязанных scope `runs`/`cohorts`).
- `DELETE /api/research/folders` `{ "scope": "runs", "folder": "Постфлоп/Ривер", "expected_db_uuid": "<optional>" }` — безопасное удаление папки (`409 Conflict` при несовпадении `expected_db_uuid` для `runs`/`cohorts`; вложенные отчёты и подпапки поднимаются на уровень выше, ничего не удаляется).
- `PATCH /api/research/{run_id}/folder` `{ "folder": "Постфлоп", "expected_db_uuid": "<optional>" }` и `PATCH /api/research/presets/{preset_id}/folder` `{ "folder": "Постфлоп" }` — переместить элемент в папку или в корень (`""`).
- `DELETE /api/research/{run_id}?expected_db_uuid=<optional>` (или заголовок `X-Expected-Db-Uuid`) — удалить сохранённый отчёт (`409 Conflict` при смене активной базы).
- `GET /api/research/{run_id}/export` и `POST /api/research/import` — выгрузка/загрузка отдельного готового отчёта (`.pdreport.json`), который открывается на другой машине даже без исходной `.pddb`.

### 7.3 Нативный отчёт «Банки, позиции и стеки», «Мои споты» и «Сила руки» (`POST /api/research/pots-report`)

Поддерживает кастомные границы стеков (`stack_edges_bb`), банков (`pot_edges_bb`), пороги выигрыша/проигрыша (`min_won_bb`, `min_lost_bb`, `min_abs_net_bb`, `net_scope: "whole_hand" | "postflop"`), вложения без анте (`min_invested_bb`, `max_invested_bb`), мультивей (`flop_players: "hu" | "three_way" | "multiway"`), `allin_preflop`, `pot_types`, канонические фильтры банков по вложению/сценарию (`stas_tags`: `net_2_13`, `net_13_30`, `net_gt_30`, `way3_flop`, `allin_pf`, `bust`), вкладку **«Сила руки»** (`sections.by_hand_strength`, `hand_strength_street`: `"last"` | `"flop"` | `"turn"` | `"river"`, drilldown `{ "kind": "hand_strength", "slot": 0..18 | null, "street": ... }`), фильтр по произвольной покерной линии из конструктора статов (`spot_stat_spec: PlainBuilderSpec`, `spot_stat_match: "act"` | `"opp"`), сохранение в папку текущей базы (`save: true, folder: "..."`), сохранение шаблона (`save_preset_name`) и **постоянные пользовательские споты с вложенными папками** (`kind: "pots_spot"` + `scope: "spots"` в `/api/research/presets` и `/api/research/folders`), не пропадающие при смене базы или обновлении.

### 7.4 Фоновый автоимпорт из папок (`GET/POST /api/auto-import/*`)

- `GET /api/auto-import/discover` — read-only поиск стандартных папок румов и Hand2Note 3 на ПК.
- `POST /api/auto-import/folders` — подключить папку рума, архив H2N или кастомную папку для оригиналов GG / CoinPoker (с `rename_hero_to` и привязкой к конкретной `target_db_path`).
- `POST /api/auto-import/scan-now` — принудительно просканировать новые/изменившиеся файлы прямо сейчас без дублей.

### 7.5 Портативный конфиг-пак (`.pdpack.json`, `hand2note5-pack-v1`)

Для переноса готовых наборов попапов и статов между машинами или генерации оффлайн используйте формат `.pdpack.json`:

- Поля верхнего уровня: `format: "hand2note5-pack-v1"`, `exported_at` (unix sec), опционально `pack_name`, массивы `popups` (`{ name, source, theme_json, layout }`), `custom_stats` (`{ stat_id, name, category, spec_json }`), `research_presets`, `aliases`, `sizing_buckets`.
- Экспорт через HTTP: `POST /api/config/export` с `popup_ids: [...]` и `auto_include_popup_custom_stats: true` (по умолчанию) сам подтянет все кастомные статы и транзитивные формульные зависимости попапа.
- Импорт: `POST /api/config/import` с политикой конфликтов (`skip` / `overwrite` / `rename`), либо программно оффлайн через `save_custom_stat(...)` и `save_popup(...)` в Python SDK.
