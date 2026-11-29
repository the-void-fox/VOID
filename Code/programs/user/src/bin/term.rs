//! `term` — терминал-мультиплексор VOID на крейтах ereb (Вехи 97 и 99, ADR 0014).
//!
//! Веха 97 сняла потолок 256 глифов: экран стал пикселями, а глифы — настоящим TrueType.
//! Веха 99 добавила то, ради чего вся фаза и затевалась: **панели с живыми процессами**.
//!
//! ```text
//!   клавиатура ─→ префикс? ─да→ команда мультиплексора (разбить, перейти, закрыть)
//!                     └─нет→ отложенный ответ ребёнку ФОКУСНОЙ панели (его read_stdin)
//!
//!   ребёнок ──IPC(OP_STDOUT)──→ грид своей панели ──→ общий кадр ──→ фреймбуфер
//! ```
//!
//! ## Почему это устроено именно так
//!
//! - **Хост — обычный IPC-сервер.** Ничего нового: `net-srv` устроен так же, включая отложенные
//!   ответы. Ребёнок, спящий в `read_stdin`, спит в `SYS_CALL` к нам, и мы отвечаем ему, когда
//!   приходят клавиши. Никакого «драйвера терминала» в ядре не появилось.
//! - **Реактор не имеет права уснуть ни на одном источнике.** Клавиатура читается
//!   неблокирующе ([`sys::read_console_nonblock`], Веха 99), вывод детей — `try_recv`. Сон —
//!   только когда пусто и то и другое, и только со сроком.
//! - **Раскладка — `ereb-mux`**: дерево разбиений и навигация уже написаны и покрыты тестами в
//!   апстриме, своей геометрии не заводим.
//!
//! ## Управление
//!
//! **Ctrl-A** переводит в режим ПАНЕЛЕЙ (полоса внизу желтеет), где клавиши значат команды:
//! `|` разбить вертикально · `-` горизонтально · `h j k l` или стрелки — перейти в соседнюю
//! панель · `o` следующая по кругу · `x` закрыть · `q` выйти · Ctrl-A — отдать сам Ctrl-A
//! программе. Любая другая клавиша возвращает в обычный режим.
//!
//! Схема живёт не в `if`-ах, а в таблице биндингов `ereb-input` (Веха 99.4) — той же, что на
//! Linux.
//!
//! ## Настройка (Веха 100)
//!
//! Схема и вид **задаются конфигом системы**, а не кодом: `/etc/system/terminal.vv` — обычный
//! модуль конфигурации VOID, `rebuild` кладёт его результат в поколение, `term` читает активное
//! поколение из store и берёт свои строки:
//!
//! ```text
//! terminal font-size 18            ← настройка
//! bind normal C-a mode-pane        ← клавиша
//! bind pane | split-v
//! ```
//!
//! Конфиг у системы ОДИН (одна история поколений, один откат), читателей несколько: ядро берёт
//! `service`/`shell`, терминал — `terminal`/`bind`. На Linux ereb настраивается KDL-файлом; тут
//! незачем заводить второй язык конфигурации, когда у системы уже есть свой.
//!
//! Схема по умолчанию записана тем же текстом ([`DEFAULT_CONF`]) и разбирается тем же кодом:
//! два пути «из конфига» и «зашитый» разъехались бы при первой же правке.
//!
//! **Перечитать на ходу** — команда `reload` (по умолчанию `r` в режиме панелей, Веха 101):
//! `rebuild` в любой панели, затем `reload` — новые клавиши и кегль действуют сразу, без
//! перезагрузки. Живые панели и их процессы не трогаются: меняется вид и таблица клавиш. Это
//! первый шаг «switch без ребута», и он целиком в userspace — поколение уже лежит в store, а
//! терминал умеет его читать.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use ereb_core::{Cell, Color, Grid, NamedColor};
use ereb_input::{Action, Bindings, KeyEvent, Keysym, ModMask, Mode};
use ereb_mux::{neighbor, Area, Direction, PaneId, PaneRect, SplitDirection, SplitTree};
use ereb_render::{GlyphCache, GridRenderer, Palette, Surface, TtfFont};
use core::sync::atomic::{AtomicU32, Ordering};

use void_user as sys;
use void_user::{stdio, win, Wait};

/// Куча: кадр 1280×800 RGBA (4 МиБ), прочитанный шрифт, гриды панелей, кэш глифов.
#[global_allocator]
static ALLOC: sys::heap::Heap<{ 48 * 1024 * 1024 }> = sys::heap::Heap::new();

// Запасной шрифт 8×16 — на случай, когда настоящего нет (Веха 114).
#[path = "../bitfont.rs"]
mod bitfont;
use bitfont::BitmapFont;
// Веха 144 — поиск файла шрифта в пакетах профиля переехал в тулкит: за тем же самым пришла
// панель, и вторая копия неминуемо разошлась бы с этой («терминал шрифт нашёл, панель нет»).
// Терминалу из тулкита нужен только этот модуль; остальное отсечёт LTO.
#[path = "../ui/mod.rs"]
mod ui;

/// Окно фреймбуфера в нашем адресном пространстве: между образом и кучей.
const FB_VA: usize = 0x5000_0000;

/// Размер окна терминала, когда он живёт под композитором (Веха 118).
/// Кадр не чаще, чем раз в 16 мс (примерно 60 в секунду). Терминал — не игра: показывать поток
/// вывода чаще, чем его успевает прочесть глаз, значит платить за каждую строку целым окном.
const FRAME_NS: u64 = 16_000_000;

const WIN_W: u16 = 900;
const WIN_H: u16 = 520;

/// Куда терминал кладёт кадр.
///
/// Один бинарь, два режима — и выбор делается САМ, по наличию композитора в окружении. Так
/// `term` остаётся и спасательным шеллом на голой машине (владеет экраном), и обычным окном,
/// когда окна есть. Заводить ради этого две программы значило бы поддерживать два терминала.
enum Out {
    /// Экран целиком: пишем прямо во фреймбуфер (`mmio:fb`).
    Screen,
    /// Окно композитора: рисуем прямо в ОБЩИЙ буфер кадра (Веха 129).
    ///
    /// Своей копии больше нет. До этой вехи терминал собирал кадр у себя и отдавал изменившиеся
    /// строки объектом store — и по замеру платил не за пиксели, а за бухгалтерию вокруг них
    /// ([[compositor-damage]]). Теперь оба режима устроены одинаково: есть адрес, по которому
    /// лежит кадр, и весь рисующий код о разнице не знает.
    Window { win: sys::win::Window },
}

impl Out {
    /// Адрес, по которому лежит левый верхний пиксель кадра.
    fn base(&mut self) -> usize {
        match self {
            Out::Screen => FB_VA,
            Out::Window { win } => win.pixels().as_ptr() as usize,
        }
    }
    /// Сказать композитору, что ПОЛОСА строк `y0..y1` (в пикселях) изменилась. Экрану говорить
    /// нечего — там кадр уже на месте.
    ///
    /// Полосу, а не кадр: перерисовывать весь экран из-за одной изменившейся строки текста —
    /// работа композитора впустую (Веха 118).
    fn present_rows(&self, info: &sys::VideoInfo, y0: usize, y1: usize) {
        let Out::Window { win } = self else { return };
        let y0 = y0.min(info.height);
        let y1 = y1.min(info.height);
        if y1 <= y0 {
            return;
        }
        win.damage(0, y0 as u16, info.width as u16, (y1 - y0) as u16);
    }
    fn windowed(&self) -> bool {
        matches!(self, Out::Window { .. })
    }

    /// Сдвинуть кадр вверх на `dy` пикселей — прокрутка текста.
    ///
    /// Веха 129: копия ОДНА, и двигаем мы её сами обычным `copy_within`. Прежде копий было две
    /// (наша и композитора), и вторую приходилось двигать отдельной операцией протокола, чтобы
    /// не пересылать мегабайт на каждую напечатанную строку (Веха 120.3).
    /// Отвечает, СОСТОЯЛСЯ ли сдвиг. Это не вежливость: вызывающий по ответу решает, можно ли
    /// верить памяти о прошлом кадре. Сдвиг мог не состояться (не то окно, не та геометрия), и
    /// тогда сдвинутая память соврала бы — а враньё здесь выглядит как полоса старых строк,
    /// которую никто не перерисовывает, потому что «она не менялась».
    fn scroll_up(&mut self, info: &sys::VideoInfo, dst_y: usize, src_y: usize, h: usize) -> bool {
        let Out::Window { win } = self else { return false };
        if src_y <= dst_y || h == 0 {
            return false;
        }
        let _ = info;
        win.scroll(dst_y as u16, (src_y + h) as u16, (src_y - dst_y) as i16)
    }
}

/// СХЕМА КЛАВИШ по умолчанию — тем же текстом, каким её задаёт конфиг поколения. Так «как оно
/// устроено из коробки» читается глазами, а разбор остаётся ОДИН: две ветки, «зашитая» и
/// «из конфига», разъехались бы при первой же правке схемы.
///
/// Только клавиши. До Вехи 148.8 здесь стояли ещё три строки `terminal …` — и они ПЕРЕБИВАЛИ
/// конфиг: применяется этот текст ПОСЛЕ поколения (и только если поколение не назвало ни одной
/// клавиши), так что `terminal("font-size", 13)` в системе без своих `bind` молча не работал.
/// Умолчания кегля, шелла и его аргументов теперь названы один раз — в [`Conf::load`].
/// Веха 150 — сколько байт вставляется за раз. Буфер на стеке: `term` живёт с кучей, но класть
/// туда мегабайтный текст незачем — вставка в командную строку длиннее нескольких килобайт это
/// уже не вставка, а файл, и его место в store, а не в argv. Обрезка ГОВОРИТСЯ в журнал.
const PASTE_MAX: usize = 4096;

const DEFAULT_CONF: &str = "\
bind normal C-a mode-pane
bind normal C-S-v paste
bind pane C-a literal-prefix
bind pane | split-v
bind pane - split-h
bind pane o next-pane
bind pane x close
bind pane q quit
bind pane r reload
bind pane v paste
bind pane h go-left
bind pane j go-down
bind pane k go-up
bind pane l go-right
bind pane Left go-left
bind pane Down go-down
bind pane Up go-up
bind pane Right go-right
bind pane PageUp scroll-up
bind pane PageDown scroll-down
bind pane Home scroll-top
bind pane End scroll-bottom
bind normal S-PageUp scroll-up
bind normal S-PageDown scroll-down
";


// ── клавиши: байты консоли → события ereb (Веха 99.4) ────────────────────────
//
// Управление раньше было заглушкой: один префикс и пять жёстко зашитых букв. Теперь работает
// то, что уже написано и покрыто тестами в апстриме ereb: таблица биндингов, режимы и навигация
// по направлениям (`ereb_input`, `ereb_mux::neighbor`).
//
// Промежуточное звено пришлось написать здесь: ereb на Linux получает события от xkbcommon, а
// нам консоль отдаёт СЫРЫЕ БАЙТЫ. Значит нужен разбор — управляющие коды, ASCII и ANSI-по-
// следовательности стрелок. Ровно тот же разбор делает любой терминал на своём входе.

/// Конечный автомат разбора: терминал шлёт стрелки как `ESC [ A`, и решить, что это, можно
/// только увидев следующие байты.
#[derive(Clone, Copy, PartialEq)]
enum KeyScan {
    Ground,
    Esc,
    /// Внутри `ESC [ …`: копим числовые параметры. До Вехи 116 они просто ГЛОТАЛИСЬ, и любая
    /// последовательность вида `ESC [ N ~` считалась Delete — то есть PageUp работал как
    /// Delete, а прокрутки не было в принципе.
    Csi {
        num: u16,
        /// Второй параметр (`ESC [ 5 ; 2 ~`) — модификатор xterm: 2 = Shift, 5 = Ctrl.
        modn: u16,
        /// Видели `;` — цифры идут во второй параметр.
        after_semi: bool,
    },
    /// Веха 120 — хвост многобайтного символа UTF-8. Без этого состояния каждый байт выше 0x7F
    /// становился ОТДЕЛЬНОЙ клавишей с текстом `b as char`, то есть кодовой точкой Latin-1, и
    /// [`encode`] честно перекодировал её обратно в UTF-8 — уже двумя байтами. Русская буква,
    /// пришедшая двумя байтами, доезжала до программы четырьмя: набрать кириллицу в панели
    /// терминала было нельзя вовсе (нашлось, когда в панели появился редактор).
    Utf8 {
        need: u8,
        len: u8,
        buf: [u8; 4],
    },
}

/// Разобрать байт. `Some(event)` — клавиша сложилась; `None` — ждём продолжения.
fn decode(state: &mut KeyScan, b: u8) -> Option<KeyEvent> {
    match *state {
        KeyScan::Ground => match b {
            0x1b => {
                *state = KeyScan::Esc;
                None
            }
            // Клавиши с ИМЕНЕМ — раньше Ctrl+буквы: их байты (0x08, 0x09, 0x0d) лежат внутри
            // диапазона управляющих, и на байтовой консоли Backspace неотличим от Ctrl-H,
            // Tab от Ctrl-I, Enter от Ctrl-M. Читаем их как названные клавиши: именно их
            // человек и нажал. Цена — Ctrl-H/I/M нельзя привязать; это честнее, чем «Enter не
            // работает, потому что он на самом деле Ctrl-M» (до Вехи 100 так и было — три
            // ветки ниже были недостижимы, а Enter спасал лишь обратный перевод в [`encode`]).
            0x7f | 0x08 => Some(KeyEvent::new(Keysym::BACKSPACE, ModMask::empty())),
            b'\r' | b'\n' => Some(KeyEvent::new(Keysym::RETURN, ModMask::empty())),
            b'\t' => Some(KeyEvent::new(Keysym::TAB, ModMask::empty())),
            // Ctrl+буква приходит управляющим байтом 1..26 — восстанавливаем букву и модификатор.
            0x01..=0x1a => {
                let ch = (b'a' + b - 1) as char;
                Some(KeyEvent::new(Keysym(ch as u32), ModMask::CTRL))
            }
            // Начало многобайтного символа: сам по себе он не клавиша, ждём продолжения.
            0xc0..=0xf7 => {
                let need = if b >= 0xf0 {
                    4
                } else if b >= 0xe0 {
                    3
                } else {
                    2
                };
                let mut buf = [0u8; 4];
                buf[0] = b;
                *state = KeyScan::Utf8 { need, len: 1, buf };
                None
            }
            // Одинокий байт продолжения (0x80..0xBF) или 0xF8+ — не начало символа: глотаем,
            // иначе он уедет в программу обломком чужой буквы.
            0x80..=0xbf | 0xf8..=0xff => None,
            _ => {
                // Печатный байт: keysym совпадает с кодом символа (латиница ASCII).
                let mut k = KeyEvent::new(Keysym(b as u32), ModMask::empty());
                k.text.push(b as char);
                Some(k)
            }
        },
        KeyScan::Utf8 { need, len, mut buf } => {
            if b & 0xc0 != 0x80 {
                // Последовательность оборвалась — начатое выбрасываем и разбираем этот байт
                // заново: он начало чего-то нового, а не продолжение испорченного.
                *state = KeyScan::Ground;
                return decode(state, b);
            }
            buf[len as usize] = b;
            let len = len + 1;
            if len < need {
                *state = KeyScan::Utf8 { need, len, buf };
                return None;
            }
            *state = KeyScan::Ground;
            let ch = core::str::from_utf8(&buf[..len as usize]).ok()?.chars().next()?;
            // Keysym — кодовая точка символа: привязать к ней клавишу можно, но схема этого не
            // делает, и событие уходит в программу через `text` в исходных байтах.
            let mut k = KeyEvent::new(Keysym(ch as u32), ModMask::empty());
            k.text.push(ch);
            Some(k)
        }
        KeyScan::Esc => {
            if b == b'[' {
                *state = KeyScan::Csi { num: 0, modn: 0, after_semi: false };
                None
            } else {
                *state = KeyScan::Ground;
                Some(KeyEvent::new(Keysym::ESCAPE, ModMask::empty()))
            }
        }
        KeyScan::Csi { num, modn, after_semi } => {
            // Цифры и `;` копим, не выходя из состояния: параметр — это и есть смысл клавиши.
            if b.is_ascii_digit() {
                let d = (b - b'0') as u16;
                *state = if after_semi {
                    KeyScan::Csi { num, modn: modn.saturating_mul(10) + d, after_semi }
                } else {
                    KeyScan::Csi { num: num.saturating_mul(10) + d, modn, after_semi: false }
                };
                return None;
            }
            if b == b';' {
                *state = KeyScan::Csi { num, modn, after_semi: true };
                return None;
            }
            *state = KeyScan::Ground;
            // Модификатор xterm приходит как «значение + 1»: 2 = Shift, 3 = Alt, 5 = Ctrl.
            let mods = match modn {
                2 => ModMask::SHIFT,
                3 => ModMask::ALT,
                5 => ModMask::CTRL,
                _ => ModMask::empty(),
            };
            let sym = match b {
                b'A' => Keysym::UP,
                b'B' => Keysym::DOWN,
                b'C' => Keysym::RIGHT,
                b'D' => Keysym::LEFT,
                b'H' => Keysym::HOME,
                b'F' => Keysym::END,
                b'~' => match num {
                    1 | 7 => Keysym::HOME,
                    3 => Keysym::DELETE,
                    4 | 8 => Keysym::END,
                    5 => Keysym::PAGE_UP,
                    6 => Keysym::PAGE_DOWN,
                    _ => return None,
                },
                _ => return None,
            };
            Some(KeyEvent::new(sym, mods))
        }
    }
}

/// Веха 127 — событие ОКНА → внутреннее событие клавиши, минуя разбор escape-кодов.
///
/// Композитор отдаёт клавишу целиком (код, модификаторы, символ), поэтому собирать её обратно из
/// байтов незачем: [`decode`] нужен там, где источник байтовый — консоль ядра и serial. Так и
/// устроен любой эмулятор терминала: наружу от него идут байты, внутрь приходят события.
///
/// `sym` и `ch` различаются, и это существенно: схема привязана к КЛАВИШЕ (`bind pane h go-left`),
/// а в программу уходит СИМВОЛ. У `Ctrl+A` это `sym = 'a'`, `ch = 0x01` — привязка сработает по
/// букве, а управляющий байт соберёт [`encode`].
fn win_key(sym: u16, mods: u8, ch: u16) -> KeyEvent {
    let mut m = ModMask::empty();
    if mods & win::modk::SHIFT != 0 {
        m |= ModMask::SHIFT;
    }
    if mods & win::modk::CTRL != 0 {
        m |= ModMask::CTRL;
    }
    if mods & win::modk::ALT != 0 {
        m |= ModMask::ALT;
    }
    let keysym = match sym {
        sys::win::sym::RETURN => Keysym::RETURN,
        sys::win::sym::ESCAPE => Keysym::ESCAPE,
        sys::win::sym::TAB => Keysym::TAB,
        sys::win::sym::BACKSPACE => Keysym::BACKSPACE,
        sys::win::sym::DELETE => Keysym::DELETE,
        0x106 => Keysym::INSERT,
        sys::win::sym::LEFT => Keysym::LEFT,
        sys::win::sym::RIGHT => Keysym::RIGHT,
        sys::win::sym::UP => Keysym::UP,
        sys::win::sym::DOWN => Keysym::DOWN,
        sys::win::sym::HOME => Keysym::HOME,
        sys::win::sym::END => Keysym::END,
        sys::win::sym::PAGE_UP => Keysym::PAGE_UP,
        sys::win::sym::PAGE_DOWN => Keysym::PAGE_DOWN,
        c => Keysym(c as u32),
    };
    let mut k = KeyEvent::new(keysym, m);
    // Текст — только у печатающих клавиш и только без Ctrl. Управляющие символы сюда не кладём
    // по той же причине, что и [`decode`]: Enter это Enter, а не Ctrl-M, и байт для программы
    // соберёт `encode` — иначе `Ctrl+A` уехал бы в неё буквой `a`.
    if ch != 0 && !m.contains(ModMask::CTRL) {
        if let Some(c) = char::from_u32(ch as u32) {
            if !c.is_control() {
                k.text.push(c);
            }
        }
    }
    k
}

/// Обратный перевод: событие → байты для программы в панели. Нужен потому, что перехваченными
/// оказываются НЕ все клавиши, а непойманные обязаны дойти до ребёнка в том же виде, в каком их
/// ждёт любая программа.
fn encode(k: &KeyEvent) -> Vec<u8> {
    if !k.text.is_empty() && !k.mods.contains(ModMask::CTRL) {
        return k.text.as_bytes().to_vec();
    }
    match k.keysym {
        Keysym::UP => b"\x1b[A".to_vec(),
        Keysym::DOWN => b"\x1b[B".to_vec(),
        Keysym::RIGHT => b"\x1b[C".to_vec(),
        Keysym::LEFT => b"\x1b[D".to_vec(),
        Keysym::HOME => b"\x1b[H".to_vec(),
        Keysym::END => b"\x1b[F".to_vec(),
        Keysym::DELETE => b"\x1b[3~".to_vec(),
        Keysym::RETURN => vec![b'\r'],
        Keysym::TAB => vec![b'\t'],
        Keysym::BACKSPACE => vec![0x7f],
        Keysym::ESCAPE => vec![0x1b],
        Keysym(c) if k.mods.contains(ModMask::CTRL) && (b'a' as u32..=b'z' as u32).contains(&c) => {
            vec![(c as u8 - b'a') + 1]
        }
        Keysym(c) if c < 0x80 => vec![c as u8],
        _ => Vec::new(),
    }
}

// ── настройка: строки конфига системы → схема управления (Веха 100) ──────────
//
// Префикс — Ctrl-A (как в screen): он переводит в режим `Pane`, где клавиши значат команды
// мультиплексора, а не текст. Один режим вместо «префикс + одна клавиша» — потому что так
// устроен `ereb_input`, и так можно жать несколько команд подряд, не повторяя префикс.
// Всё это — лишь ЗНАЧЕНИЕ ПО УМОЛЧАНИЮ: и клавиши, и режимы приходят строками конфига.

/// Одна клавиша схемы: разобранное сочетание, ИСХОДНЫЙ текст клавиши (для подсказки в
/// статус-баре — врущая подсказка хуже отсутствующей) и имя действия.
struct KeyBind {
    mode: Mode,
    mods: ModMask,
    sym: Keysym,
    key: String,
    action: String,
}

/// Настройки терминала: схема управления плюс то, что нельзя поменять на лету.
struct Conf {
    binds: Vec<KeyBind>,
    table: Bindings,
    font_px: u32,
    /// Шрифт: абсолютный путь либо имя файла, которое ищется в пакетах профиля (Веха 114).
    /// `None` — конфиг про шрифт молчит, рисуем встроенным битмапным.
    font: Option<String>,
    shell: Vec<u8>,
    shell_args: Vec<u8>,
}

impl Conf {
    /// Собрать настройки: конфиг активного поколения поверх умолчаний, а схему клавиш — из
    /// [`DEFAULT_CONF`], если поколение не назвало ни одной.
    fn load() -> Conf {
        let mut c = Conf {
            binds: Vec::new(),
            table: Bindings::new(),
            font_px: 18,
            font: None,
            shell: b"bin/vvsh".to_vec(),
            // Без `repl` vvsh печатает справку и выходит — панель умирала мгновенно, и выглядело
            // это как «мультиплексор не работает».
            shell_args: b"repl".to_vec(),
        };
        if let Some(text) = read_generation() {
            // Веха 178 — язык интерфейса из того же текста поколения, что и всё остальное.
            sys::i18n::set_from_config(&text);
            c.apply(&text);
        }
        // Пустая схема — не «терминал без клавиш», а «конфиг про клавиши не говорил».
        // Схема задаётся ЦЕЛИКОМ: слияние с умолчаниями означало бы, что клавишу нельзя отвязать.
        if c.binds.is_empty() {
            c.apply(DEFAULT_CONF);
        }
        for b in &c.binds {
            c.table.bind(b.mode, b.mods, b.sym, action_of(&b.action));
        }
        c
    }

    /// Разобрать строки конфига. Чужие строки (`service`, `shell`, …) и непонятные пропускаются:
    /// текст поколения общий, и ругаться на строки соседа терминалу не на что.
    fn apply(&mut self, text: &str) {
        for e in void_conf::entries(text) {
            let mut w = e.words();
            match e.kind {
                "bind" => {
                    let (Some(m), Some(k), Some(a)) = (w.next(), w.next(), w.next()) else {
                        continue;
                    };
                    let (Some(mode), Some((mods, sym))) = (parse_mode(m), parse_key(k)) else {
                        continue;
                    };
                    self.binds.push(KeyBind {
                        mode,
                        mods,
                        sym,
                        key: k.to_string(),
                        action: a.to_string(),
                    });
                }
                // Значение берётся ХВОСТОМ, а не первым словом: в конфиге это одна строка в
                // кавычках, и пробел внутри неё законен (`shell-args "repl -i"`, имя файла
                // шрифта с пробелом, путь). До Вехи 148.8 хвост склеивался обратно вручную и
                // только у `shell-args` — у прочих ключей конец значения просто пропадал.
                "terminal" => {
                    let val = e.tail();
                    match e.key() {
                        // Кегль ограничен с обеих сторон: слишком мелкий нечитаем, слишком
                        // крупный оставляет от экрана десяток знакомест.
                        "font-size" => {
                            if let Ok(n) = val.parse::<u32>() {
                                self.font_px = n.clamp(8, 48);
                            }
                        }
                        // Веха 114 — шрифт приходит ФАЙЛОМ: `/путь/шрифт.ttf` или просто имя
                        // файла, которое ищется в установленных пакетах. Имя без пути — чтобы в
                        // конфиге не появлялись хэши store (тот же довод, что у `packages`).
                        "font" => self.font = Some(val.to_string()),
                        "shell" => self.shell = val.as_bytes().to_vec(),
                        "shell-args" => self.shell_args = val.as_bytes().to_vec(),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    /// Клавиша, которой в режиме `mode` привязано действие `action` (как её написали в конфиге).
    fn key_for(&self, mode: Mode, action: &str) -> Option<&str> {
        self.binds
            .iter()
            .find(|b| b.mode == mode && b.action == action)
            .map(|b| b.key.as_str())
    }
}

/// Имя действия из конфига → действие ereb. Неизвестное имя остаётся `Custom` и до реактора
/// доходит как есть — там оно тихо ничего не делает (и режим сбрасывается).
fn action_of(name: &str) -> Action {
    match name {
        "mode-pane" => Action::EnterMode(Mode::Pane),
        "mode-normal" => Action::EnterMode(Mode::Normal),
        "mode-tab" => Action::EnterMode(Mode::Tab),
        "mode-scroll" => Action::EnterMode(Mode::Scroll),
        "next-pane" => Action::NextPane,
        other => Action::Custom(other.into()),
    }
}

fn parse_mode(s: &str) -> Option<Mode> {
    match s {
        "normal" => Some(Mode::Normal),
        "pane" => Some(Mode::Pane),
        "tab" => Some(Mode::Tab),
        "scroll" => Some(Mode::Scroll),
        _ => None,
    }
}

/// `C-a` → (Ctrl, «a»); `|` → сам символ; `Left` → keysym стрелки. Модификаторы префиксами,
/// как в tmux/emacs: `C-` Ctrl, `A-` Alt, `S-` Shift.
fn parse_key(tok: &str) -> Option<(ModMask, Keysym)> {
    let mut mods = ModMask::empty();
    let mut rest = tok;
    // Голый `-` — это клавиша «минус», а не хвост модификатора: проверяем длину.
    while rest.len() > 2 {
        let (m, tail) = rest.split_at(2);
        match m {
            "C-" => mods |= ModMask::CTRL,
            "A-" => mods |= ModMask::ALT,
            "S-" => mods |= ModMask::SHIFT,
            _ => break,
        }
        rest = tail;
    }
    let sym = match rest {
        "Left" => Keysym::LEFT,
        "Right" => Keysym::RIGHT,
        "Up" => Keysym::UP,
        "Down" => Keysym::DOWN,
        "Home" => Keysym::HOME,
        "PageUp" | "PgUp" => Keysym::PAGE_UP,
        "PageDown" | "PgDn" => Keysym::PAGE_DOWN,
        "End" => Keysym::END,
        "Delete" => Keysym::DELETE,
        "Enter" | "Return" => Keysym::RETURN,
        "Tab" => Keysym::TAB,
        "Esc" | "Escape" => Keysym::ESCAPE,
        "Space" => Keysym::SPACE,
        "Backspace" => Keysym::BACKSPACE,
        _ => {
            let mut ch = rest.chars();
            let c = ch.next()?;
            if ch.next().is_some() {
                return None; // не одиночный символ и не известное имя — не клавиша
            }
            Keysym(c as u32)
        }
    };
    Some((mods, sym))
}

/// Текст активного поколения из store: `system/current` → имя → `system/<имя>`. Это ровно тот
/// текст, по которому ядро подняло систему, — терминал берёт из него свои строки.
fn read_generation() -> Option<String> {
    let cap = store_cap()?;
    let name = read_root(cap, b"system/current")?;
    let name = core::str::from_utf8(&name).ok()?.trim().to_string();
    let mut root = b"system/".to_vec();
    root.extend_from_slice(name.as_bytes());
    String::from_utf8(read_root(cap, &root)?).ok()
}

/// Право на store: по имени (Веха 99.1), иначе перебором. Проба безобидна — чтение корня ничего
/// не меняет, а без права мы просто останемся при умолчаниях.
fn store_cap() -> Option<usize> {
    let readable = |c: usize| {
        let mut id = [0u8; 32];
        c != sys::NO_CAP && sys::obj_get_root(c, b"system/current", &mut id) == 32
    };
    sys::cap_named("STORE")
        .filter(|&c| readable(c))
        .or_else(|| (0..8).map(sys::start_cap).find(|&c| readable(c)))
}

/// Содержимое именованного корня store.
fn read_root(cap: usize, name: &[u8]) -> Option<Vec<u8>> {
    let mut id = [0u8; 32];
    if sys::obj_get_root(cap, name, &mut id) != 32 {
        return None;
    }
    let mut buf = vec![0u8; 64 * 1024];
    let n = sys::obj_get(cap, &id, &mut buf);
    if n == 0 || n > buf.len() {
        return None;
    }
    buf.truncate(n);
    Some(buf)
}

/// Всё, что зависит от КЕГЛЯ: шрифт, кэш глифов, рендер, поверхность кадра и геометрия экрана
/// в знакоместах. Отдельной структурой ровно потому, что настройки перечитываются на ходу
/// (Веха 101): смена `font-size` меняет и размер ячейки, и число колонок/строк, и размер кадра —
/// то есть всё это разом, а не по кусочку.
/// Откуда взяты глифы. Два источника вместо одного — не роскошь: настоящий шрифт лежит файлом
/// вне бинаря и может отсутствовать, а терминал обязан подняться в любом случае (Веха 114).
enum TermFont {
    Ttf(TtfFont),
    Bitmap(BitmapFont),
}

impl ereb_render::Rasterizer for TermFont {
    fn metrics(&self) -> ereb_render::CellMetrics {
        match self {
            TermFont::Ttf(f) => f.metrics(),
            TermFont::Bitmap(f) => f.metrics(),
        }
    }
    fn rasterize(
        &mut self,
        ch: char,
        style: ereb_render::RenderStyle,
    ) -> ereb_render::RasterizedGlyph {
        match self {
            TermFont::Ttf(f) => f.rasterize(ch, style),
            TermFont::Bitmap(f) => f.rasterize(ch, style),
        }
    }
}

struct View {
    cache: GlyphCache<TermFont>,
    renderer: GridRenderer,
    surface: Surface,
    cols: usize,
    rows: usize,
}

/// Размер знакоместа в пикселях — для разбора картинок (Веха 230.5).
static CELL_W: AtomicU32 = AtomicU32::new(8);
static CELL_H: AtomicU32 = AtomicU32::new(16);

/// Сколько памяти отдаём картинкам одной панели. Терминал не альбом: когда предел пройден,
/// самые старые забываются вместе с их показами.
const PICS_MAX: usize = 8 * 1024 * 1024;

impl View {
    fn build(conf: &Conf, info: &sys::VideoInfo) -> Option<View> {
        let font = load_font(conf);
        let cache = GlyphCache::new(font);
        let metrics = cache.metrics();
        let palette = Palette::default();
        let renderer = GridRenderer::new(palette, metrics);
        // Геометрия в знакоместах; последняя строка — статус-бар мультиплексора.
        let cols = (info.width / metrics.width.max(1) as usize).max(8);
        let rows = (info.height / metrics.height.max(1) as usize).max(4);
        let (w, h) = renderer.pixel_size(cols, rows);
        let surface = Surface::new(w, h, palette.background);
        // Веха 230.5 — размер знакоместа нужен разбору картинок, а он живёт в обработчике
        // запросов, куда вид не передаётся. Статиком, потому что величина на терминал одна:
        // шрифт выбирается при подъёме и дальше не меняется.
        CELL_W.store(metrics.width.max(1) as u32, Ordering::Relaxed);
        CELL_H.store(metrics.height.max(1) as u32, Ordering::Relaxed);
        Some(View { cache, renderer, surface, cols, rows })
    }

    /// Высота знакоместа в пикселях (шаг переноса строк на экран).
    fn cell_h(&self) -> usize {
        self.renderer.metrics().height.max(1) as usize
    }
}

/// Сказать что-то человеку. В графическом режиме консоль ядра уезжает в serial, поэтому это
/// единственный способ терминала пожаловаться на себя — экран он в этот момент ещё не рисует.
fn log_line(s: &str) {
    sys::write_console(s.as_bytes());
    sys::write_console(b"\n");
}

/// Взять шрифт: сперва названный конфигом файл, иначе встроенный битмапный.
///
/// О неудаче говорится ВСЛУХ и с причиной. Молчаливый откат на запасной шрифт был бы худшим из
/// исходов: человек написал в конфиге путь, увидел не тот шрифт и не узнал, ошибся ли он в пути,
/// забыл ли поставить пакет или файл оказался не шрифтом.
fn load_font(conf: &Conf) -> TermFont {
    if let Some(name) = conf.font.as_deref() {
        match ui::font::find(name) {
            Some(bytes) => match TtfFont::from_vec(bytes, conf.font_px) {
                Ok(f) => return TermFont::Ttf(f),
                Err(_) => log_line(&alloc::format!("[term] {} — не разбирается как шрифт", name)),
            },
            None => {
                log_line(&alloc::format!(
                    "[term] шрифт {} не найден (ни путь, ни пакет профиля)",
                    name
                ));
                // «Не найден» — половина ответа. Вторая половина: а что там ЕСТЬ. Без неё
                // человек остаётся гадать между опечаткой в имени, не тем пакетом и не той
                // раскладкой внутри пакета — и идёт выяснять это глазами по скриншоту.
                ui::font::list();
            }
        }
    }
    // Кегль у растрового шрифта кратен 16, и просьбу «18» он выполнить не может. Говорим, что
    // получилось на самом деле: молча нарисовать не то — худший исход из возможных.
    let f = BitmapFont::new(conf.font_px);
    // Веха 228 — ОДИН раз на запуск, а не на каждую панель. Шрифт берётся при создании каждого
    // вида, и в сеансе с парой терминалов одна и та же строка про кегль печаталась по шесть раз.
    // Сказать нужно ровно однажды: сообщение про машину, а не про панель.
    static SAID_ONCE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if !SAID_ONCE.swap(true, core::sync::atomic::Ordering::Relaxed) {
        log_line(&alloc::format!(
        "[term] рисую встроенным шрифтом 8×16 (кегль {} вместо {}); настоящий задаётся так: \
         packages(\"…\") + terminal(\"font\", \"имя.ttf\")",
        f.effective_px(),
        conf.font_px
    ));
    }
    TermFont::Bitmap(f)
}

/// Панель: грид, разбор ANSI, ребёнок и его отложенный запрос ввода.
struct Pane {
    id: PaneId,
    grid: Grid,
    parser: vte::Parser,
    /// Номер процесса-ребёнка (`None` — запустить не удалось либо он уже завершился).
    child: Option<usize>,
    /// Ребёнок спит в `read_stdin` и ждёт ответа. Копим клавиши, пока он не спросит, и отвечаем
    /// сразу, как есть и запрос, и байты, — иначе ввод терялся бы между этими событиями.
    pending_read: Option<usize>,
    /// Сколько байт ребёнок готов принять в этом чтении (Веха 101). Отвечать больше нельзя:
    /// лишнее ядро отрежет по его буферу, а из нашей очереди мы бы его уже удалили — так
    /// терялись куски строки, набранной быстрее, чем её забирают.
    pending_want: usize,
    /// Не отданный ввод этой панели.
    inbox: Vec<u8>,
    /// На сколько строк вьюпорт поднят в историю (0 — «внизу», как обычно). Веха 116:
    /// у грида scrollback был с самого начала, но смотреть в него было нечем.
    scroll: usize,
    /// Веха 223.7 — человек нажал Ctrl+C: ответить этим на ближайшее чтение.
    intr: bool,
    /// Веха 223.7 — размер панели сменился: сказать об этом ближайшему чтению.
    ///
    /// Это замена `SIGWINCH`, и она дешевле его: программа и так ходит к нам за вводом, а
    /// спрашивать размер (`OP_WINSIZE`) умела всегда — ей не хватало лишь повода.
    resized: bool,
    /// Веха 223.7 — сколько раз подряд просили прервать, а программа всё живёт. Второй раз
    /// кладёт насмерть: человек попросил дважды, и отказывать ему больше не за что.
    intr_count: u8,
    /// Веха 228.3 — ЧТО НАПИСАЛ РЕБЁНОК в этом сеансе, сырыми байтами. Это и есть то, что
    /// уезжает в сеанс при сохранении.
    ///
    /// Раньше сохранялся СОСКОБ С ЭКРАНА: знаки из ячеек грида, без атрибутов.
    /// Отсюда шли обе беды сразу — прошлый сеанс возвращался чёрно-белым (цвета живут в
    /// атрибутах, а их соскоб не брал), и его приходилось отделять видимой чертой, потому что
    /// иначе сохранённое росло само на себе: восстановленный вывод попадал в следующий соскоб.
    ///
    /// Сырые байты снимают оба: в них escape-последовательности цвета как были, а чужого в них
    /// нет по построению — это ровно то, что ребёнок написал ПОСЛЕ восстановления.
    out_log: Vec<u8>,
    /// Веха 230.5 — КАРТИНКИ (протокол Kitty): то, что принято от ребёнка и что показано.
    ///
    /// Картинка хранится ОТДЕЛЬНО от размещения, потому что одна и та же может быть показана
    /// дважды (протокол это умеет, и это дешевле, чем переслать её второй раз).
    pics: Vec<Pic>,
    places: Vec<Place>,
    /// Копится APC-последовательность, пока не пришёл её конец (`ESC \`): ребёнок шлёт
    /// картинку кусками, а кусок может оборваться где угодно.
    apc: Option<Vec<u8>>,
    /// Где расщепитель остановился на границе кусков (см. [`split_apc`]).
    apc_st: ApcSt,
    /// Хвост многокускового запроса (`m=1`): управляющая часть первого куска и его данные.
    pic_ctrl: Option<Vec<u8>>,
    pic_data: Vec<u8>,
    /// Картинки изменились — строки под ними перерисовать.
    pics_dirty: bool,
}

/// Принятая картинка: пиксели RGBA и размер.
struct Pic {
    id: u32,
    w: u32,
    h: u32,
    px: Vec<u8>,
}

/// Где картинка показана: левый верхний угол в ЗНАКОМЕСТАХ и сколько их занято.
///
/// В знакоместах, а не в пикселях, потому что в них живёт всё остальное в терминале: прокрутка
/// двигает строки, а не пиксели, и картинка обязана ехать вместе с текстом, рядом с которым её
/// показали.
struct Place {
    pic: u32,
    col: usize,
    row: usize,
    /// Высота в знакоместах — по ней считаются грязные строки. Ширину в них хранить незачем:
    /// в пикселях она уже есть ([`Place::pw`]), а второй мерой одного и того же мы не держим.
    rows: usize,
    /// Пиксели, уже подогнанные под знакоместа (RGBA). Масштабируем ОДИН РАЗ, при показе:
    /// кадров у терминала много, а показ один, и пересчитывать картинку на каждый кадр значило
    /// бы класть на экран ту же работу шестьдесят раз в секунду.
    px: Vec<u8>,
    pw: u32,
    ph: u32,
}

#[no_mangle]
pub extern "C" fn _start(_a0: usize, _a1: usize) -> ! {
    // Настройки читаются ПЕРВЫМИ: от них зависят и кегль шрифта (а значит вся геометрия), и то,
    // что запускать в панелях.
    let mut conf = Conf::load();
    // Веха 167 — АРГУМЕНТ-КАТАЛОГ: в нём и открыть шелл. Нужен файловому менеджеру («открыть
    // в терминале»): терминал, открытый не там, куда человек смотрит, отвечает не на тот
    // вопрос. Сам терминал в путь не вчитывается — просто передаёт его шеллу, а тот решает
    // сам (`vvsh /путь`).
    //
    // Читается ЗДЕСЬ, до первой панели: панель заводит шелл сразу, и настройка, изменённая
    // после неё, досталась бы только второй панели — то есть никому.
    {
        let argv = sys::argv::Argv::take();
        if let Some(dir) = (0..2).filter_map(|i| argv.str(i)).find(|d| d.starts_with('/')) {
            conf.shell_args = dir.as_bytes().to_vec();
        }
    }

    // Веха 118 — есть композитор? Тогда мы ОКНО, а не владелец экрана. Решение принимается
    // здесь и больше нигде: дальше по коду разница видна только в том, куда лёг кадр.
    let (mut out, mut info) = match sys::win::Window::create(WIN_W, WIN_H, sys::i18n::t("терминал")) {
        Some(win) => {
            log_line("[term] работаю окном композитора");
            // Кадр окна — RGBA по строкам без выравнивания; описываем его теми же полями, что
            // ядро отдаёт для экрана, чтобы весь рисующий код остался общим.
            let info = sys::VideoInfo {
                width: WIN_W as usize,
                height: WIN_H as usize,
                pitch: WIN_W as usize * 4,
                bpp: 32,
                rgb: [(0, 8), (8, 8), (16, 8)],
                // Буфер окна один: переключение страницы — дело экрана, а не окна в нём.
                buffers: 1,
                buffer_step: 0,
            };
            (Out::Window { win }, info)
        }
        None => {
            let Some(fb_cap) = find_fb_cap() else {
                sys::write_console("[term] нет ни композитора, ни права на экран\n".as_bytes());
                sys::exit(1);
            };
            let Some(info) = sys::video_info(fb_cap) else {
                sys::write_console("[term] ядро не отдало описание видеорежима\n".as_bytes());
                sys::exit(1);
            };
            if !sys::mmio_map(fb_cap, FB_VA) {
                sys::write_console("[term] не удалось замапить фреймбуфер\n".as_bytes());
                sys::exit(1);
            }
            // Веха 115 — сколько машина успевает писать в экран. Замер имеет смысл только у
            // владельца экрана: в окне мы пишем в обычную память.
            let (mbs32, mbs64) = measure_fb(&info);
            let frame = (info.width * info.height * (info.bpp / 8)) as u64;
            log_line(&alloc::format!(
                "[term] экран {}×{}, {} бит — заливка {} МБ/с по 4 байта, {} МБ/с по 8 (полный кадр {} мс)",
                info.width, info.height, info.bpp, mbs32, mbs64,
                frame / mbs64.max(1) / 1000,
            ));
            (Out::Screen, info)
        }
    };

    let Some(mut view) = View::build(&conf, &info) else {
        sys::write_console("[term] шрифт не разобрался\n".as_bytes());
        sys::exit(1);
    };

    // Право на ЗАПУСК ищем перебором стартовых прав, а не по фиксированному индексу: порядок
    // токенов в конфиге init — дело конфига, и он уже менялся. Перебор здесь безопасен: неудачный
    // `spawn` ничего не делает, а удастся он ровно с тем правом, у которого есть EXEC на store.
    let me = sys::self_endpoint();

    let mut tree = SplitTree::leaf(PaneId(0));
    let mut next_id = 1usize;
    // В окне мультиплексора нет: композитор уже раскладывает окна, а панели внутри окна были бы
    // вторым оконным менеджером внутри первого (предложение владельца, Веха 122.1).
    let mux = !out.windowed();
    let mut rects = layout_of(&tree, view.cols, view.rows, mux);
    let mut exec_cap = sys::NO_CAP;
    let mut panes: Vec<Pane> = vec![new_pane(PaneId(0), &rects, &mut exec_cap, me, &conf)];
    let mut focus = 0usize;
    // Веха 167.2 — ВЫДЕЛЕНИЕ МЫШЬЮ: якорь и текущая ячейка в координатах ВСЕГО кадра.
    //
    // Кадра, а не панели: кадр терминала и так собирается мозаикой из панелей в одну сетку
    // (`compose`), и выделение по ней и подсвечивается, и вычитывается. Панель тут ни при чём —
    // человек ведёт мышью по экрану, а не по дереву разбиений.
    let mut sel: Option<(usize, usize, usize, usize)> = None;
    let mut sel_drag = false;
    // Кадр, по которому выделение вычитывается: тот же, что нарисован.
    let mut sel_cells: Vec<Cell> = Vec::new();
    // Строки, подсвеченные в ПРОШЛОМ кадре: их надо перерисовать, когда подсветка ушла.
    let mut sel_rows_prev: (usize, usize) = (0, 0);

    // Веха 151 — КАК ЗОВУТ НАШЕ СОСТОЯНИЕ в store. Пришло аргументом — значит нас вернул сеанс, и
    // имя надо оставить прежним (иначе объекты копились бы от загрузки к загрузке). Не пришло —
    // заводим своё по номеру окна: номера начинаются с единицы на каждой загрузке и уникальны
    // среди живых окон, то есть именами не зарастём.
    //
    // Чужое имя не берём: `run term system/current` иначе затёр бы конфиг системы историей
    // вывода. Аргумент приезжает из НАШЕГО же ответа композитору, но набрать его руками может кто
    // угодно, и проверка стоит одной строки.
    let mut state: Option<String> = None;
    if let Out::Window { win } = &out {
        let argv = sys::argv::Argv::take();
        state = Some(match argv.str(0) {
            Some(s) if s.starts_with("app/term/") => String::from(s),
            _ => alloc::format!("app/term/{}", win.id()),
        });
        log_line(&alloc::format!(
            "[term] состояние — {}",
            state.as_deref().unwrap_or("не сохраняем")
        ));
        // Вернуть прошлый вывод — просто напечатать его в панель: она уже умеет принимать байты.
        if let (Some(name), Some(cap)) = (state.as_deref(), store_cap()) {
            if let Some(text) = read_root_text(cap, name.as_bytes()) {
                let pane = &mut panes[0];
                // Веха 228.3 — ЧЕРТЫ «выше: прошлый сеанс» БОЛЬШЕ НЕТ (просьба владельца).
                //
                // Она была не украшением: по ней при сохранении отрезали прошлый сеанс, иначе
                // восстановленное попадало в новую запись и копилось («пять одинаковых
                // приветствий подряд», Веха 204.3). Теперь отрезать нечего по построению —
                // сохраняется журнал вывода ЭТОГО сеанса (`Pane::out_log`), а не соскоб экрана,
                // в который восстановленное попадало наравне со своим.
                pane.parser.advance(&mut pane.grid, text.as_bytes());
                // Перевод строки, если прошлый сеанс кончился на приглашении: иначе новый
                // начинается ВНУТРИ старой строки («vvsh❯ vvsh — шелл VOID…»). Это не черта и
                // не разделитель — просто конец строки, которого не хватало.
                if !text.ends_with('\n') {
                    pane.parser.advance(&mut pane.grid, b"\r\n");
                }
            }
        }
    }

    // Прошлый кадр в ЯЧЕЙКАХ: по нему считаем, какие пиксельные строки реально изменились.
    // Без этого каждый чих перерисовывал весь экран — 4 МиБ записей в некэшируемую память на
    // КАЖДУЮ строку вывода. На железе это выглядело как «семидесятые».
    let mut prev_cells: Vec<Cell> = Vec::new();
    let mut mode = Mode::Normal;
    let mut scan = KeyScan::Ground;
    let mut keys = [0u8; 64];
    let mut msg = [0u8; stdio::CHUNK];
    let mut redraw = true;
    // Когда рисовали прошлый кадр (монотонные наносекунды) — см. FRAME_NS.
    let mut last_paint = 0u64;

    // Веха 115 — курсор. Позицию ведём МЫ, а не ядро: границы экрана знает тот, кто рисует.
    // Начинаем в середине — там его точно видно, а «где мой курсор» на старте не вопрос.
    let mut mx = info.width / 2;
    let mut my = info.height / 2;
    let mut mbtn = 0u8;
    let mut mouse_evs = [sys::MouseEvent { dx: 0, dy: 0, buttons: 0, wheel: 0 }; 32];
    // Веха 127: от композитора приходят СОБЫТИЯ, а не байты.
    let mut keys_from_win: Vec<KeyEvent> = Vec::new();
    // Курсор виден СРАЗУ, а не после первого движения: это рабочий стол, а не телефон —
    // «где мой курсор» не должно быть первым вопросом к системе.
    let mut cursor_drawn = true;

    loop {
        let mut worked = false;

        // ── 0. события окна (Веха 118) ─────────────────────────────────────────────────────
        // Опрашиваем НЕ блокируясь: у нас свой реактор — панели ждут ответов, и уснуть в чужом
        // вызове мы не имеем права.
        let mut new_size: Option<(usize, usize)> = None;
        if let Out::Window { win } = &mut out {
            while let Some(ev) = win.poll_event() {
                worked = true;
                match ev {
                    // Отпускания сегодня не приходят вовсе, но проверка тут не лишняя:
                    // включат — и терминал не начнёт печатать каждую букву дважды.
                    sys::win::Event::Key { sym, mods, ch, down } => {
                        if down {
                            keys_from_win.push(win_key(sym, mods, ch));
                        }
                    }
                    // Веха 167.2 — ВЫДЕЛЕНИЕ МЫШЬЮ. Терминал — это сетка знакомест, поэтому
                    // точка превращается в ячейку делением, а не поиском: тем же расчётом
                    // кадр и рисуется.
                    sys::win::Event::Button { x, y, buttons, down, .. } => {
                        if buttons & 1 != 0 && down {
                            let c = cell_at(&view, x as usize, y as usize);
                            sel = Some((c.0, c.1, c.0, c.1));
                            sel_drag = true;
                            redraw = true;
                        } else if !down {
                            // Отпустили — КОПИРУЕМ выделенное. Отдельного «копировать» у
                            // терминала нет и не нужно: выделение мышью для того и делают.
                            if sel_drag {
                                sel_drag = false;
                                // Щелчок БЕЗ протяжки — не выделение, а «сними выделение»:
                                // копировать один знак по случайному клику никто не просил.
                                if matches!(sel, Some((ac, ar, cc, cr)) if (ac, ar) == (cc, cr)) {
                                    sel = None;
                                } else if let Some(text) = sel_text(&sel_cells, view.cols, sel) {
                                    if let Some(c) = store_cap() {
                                        sys::win::clip_put(c, sys::win::CLIP_TEXT, text.as_bytes());
                                    }
                                }
                                redraw = true;
                            }
                        }
                    }
                    // Веха 169 — `0xffff` это не точка, а слово композитора «курсор УШЁЛ с
                    // поверхности» (`Event::GONE`). Считать его координатой значило класть конец
                    // выделения в последнюю ячейку кадра — ровно то «выделение куда-то уезжает»,
                    // на которое жаловался владелец. С захватом указателя (Веха 169 в `wm`) уход
                    // посреди протяжки больше не приходит вовсе, но проверка остаётся: событие
                    // это законное, и молча толковать его как точку нельзя.
                    sys::win::Event::Motion { x, y } if sel_drag && x != u16::MAX => {
                        if let Some((ac, ar, _, _)) = sel {
                            let c = cell_at(&view, x as usize, y as usize);
                            sel = Some((ac, ar, c.0, c.1));
                            redraw = true;
                        }
                    }
                    sys::win::Event::Close => {
                        sys::write_console("[term] окно закрыто — выходим\n".as_bytes());
                        // Веха 141 — СПЕРВА убить своих, потом уходить. Терминал — единственный
                        // вход к этим процессам: их stdio ведёт в НАШ эндпоинт, и без нас они
                        // остаются навсегда — живые, никому не видимые и ничего не могущие
                        // (`read_stdin` у них проваливается в консоль ядра, которой в оконном
                        // режиме тоже никто не даёт). Так после каждого закрытого окна в системе
                        // оставался лишний шелл. Тот же `kill`, что и при закрытии панели.
                        for p in panes.iter().filter_map(|p| p.child) {
                            sys::kill(p);
                        }
                        // Веха 151 — окно закрыли НАСОВСЕМ: своё состояние убираем за собой.
                        // Иначе история закрытого терминала осталась бы корнем в store навсегда —
                        // недостижимого мусора GC не собирает, корень достижим по определению.
                        if let (Some(name), Some(cap)) = (&state, store_cap()) {
                            sys::obj_del_root(cap, name.as_bytes());
                        }
                        win.destroy();
                        sys::exit(0);
                    }
                    // Размер назначает раскладка (Веха 121). Событий может прийти несколько
                    // подряд — берём последнее: промежуточные размеры рисовать незачем.
                    sys::win::Event::Resize { w, h } => new_size = Some((w as usize, h as usize)),
                    // Веха 148.1 — КОЛЕСО крутит историю вывода. До него в историю можно было
                    // заглянуть только `Shift+PageUp`, и это первое, чего человек пробует мышью.
                    //
                    // Крутится панель В ФОКУСЕ, а не под курсором: мыши у терминала нет вовсе —
                    // ни выделения, ни клика по панели, — и заводить понятие «панель под
                    // указателем» ради одного колеса значило бы сделать половину мышиной
                    // поддержки и остановиться на ней.
                    //
                    // Шаг — три строки, а не полэкрана (столько у `Shift+PageUp`): колесо крутят
                    // помалу и подряд, и страница на щелчок пролетает мимо нужного места.
                    sys::win::Event::Wheel { delta, .. } => {
                        if let Some(p) = panes.get_mut(focus) {
                            let max = p.grid.scrollback_len();
                            // Веха 223.4 — ступенька ОБЩАЯ с остальной системой: здесь стояла
                            // своя тройка, и «три строки» держались только на памяти человека.
                            let step = ui::Scroll::STEP_ROWS as usize;
                            p.scroll = if delta > 0 {
                                (p.scroll + step).min(max)
                            } else {
                                p.scroll.saturating_sub(step)
                            };
                            redraw = true;
                        }
                    }
                    // Веха 150.1 — в окно ЧТО-ТО УРОНИЛИ. Вставляем в фокусную панель, как
                    // будто набрали руками: перетащить имя корня в терминал — это ровно то же
                    // «понести имя в командную строку», ради которого делался и `Ctrl+C`, только
                    // без клавиатуры.
                    //
                    // Точку падения не смотрим: панель в окне одна (Веха 122.1), а курсор в
                    // командной строке стоит там, где стоит, — вставлять «под мышью» было бы
                    // выдумкой о том, чего в шелле нет.
                    // Веха 151 — записывается СЕАНС: сохранить историю вывода и назваться.
                    //
                    // Сохраняем ПЕРЕД ответом: композитор запишет сеанс сразу, как соберёт
                    // ответы, и «сначала скажу, потом положу» означало бы запись про объект,
                    // которого ещё нет.
                    sys::win::Event::Save => {
                        let run = match &state {
                            // Имя состояния называем ВСЕГДА, даже если записать не вышло: оно
                            // наше и остаётся нашим до конца жизни окна. Иначе вернувшийся
                            // терминал завёл бы себе новое имя, и в store копились бы брошенные
                            // истории — по одной на каждую загрузку (Веха 151.1).
                            Some(name) => {
                                if let Some(cap) = store_cap() {
                                    // Веха 228.3 — в сеанс едет то, что НАПИСАЛ РЕБЁНОК, со
                                    // всеми его цветами, а не соскоб знаков с экрана.
                                    let text = String::from_utf8_lossy(&panes[focus].out_log)
                                        .into_owned();
                                    let mut id = [0u8; 32];
                                    if !text.is_empty()
                                        && sys::obj_put(cap, text.as_bytes(), &mut id) == 0
                                    {
                                        sys::obj_set_root(cap, name.as_bytes(), &id);
                                    }
                                }
                                alloc::format!("term {}", name)
                            }
                            _ => String::from("term"),
                        };
                        win.persist(&run);
                    }
                    sys::win::Event::Drop { .. } => {
                        if paste_dropped(&mut panes, focus) > 0 {
                            redraw = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some((w, h)) = new_size {
            // Меняется ВСЁ, что считалось от размера: кадр, поверхность рендера, число
            // знакомест, раскладка панелей и гриды. Ровно то же делает перечитывание конфига
            // при смене кегля — поэтому путь общий.
            info.width = w;
            info.height = h;
            info.pitch = w * 4;
            // Веха 129 — под новый размер нужен НОВЫЙ общий буфер: старая область роздана обоим,
            // и менять её состав под работающим композитором значило бы ловить его на полукадре.
            // Не вышло — размер окна не меняем: рисовать в буфер, которого нет, хуже, чем
            // остаться прежним.
            if let Out::Window { win } = &mut out {
                if !win.resize_buf(w as u16, h as u16) {
                    log_line("[term] новый буфер кадра не вышел — остаюсь в прежнем размере");
                    info.width = win.width as usize;
                    info.height = win.height as usize;
                    info.pitch = win.width as usize * 4;
                }
            }
            if let Some(v) = View::build(&conf, &info) {
                view = v;
                rects = layout_of(&tree, view.cols, view.rows, mux);
                resize_all(&mut panes, &rects);
                prev_cells = Vec::new(); // прошлого кадра больше нет — рисуем всё заново
                redraw = true;
                worked = true;
            }
        }

        // ── 0б. мышь (только когда экран наш) ──────────────────────────────────────────────
        let mn = if out.windowed() { 0 } else { sys::mouse_read(&mut mouse_evs) };
        if mn > 0 {
            worked = true;
            let (ox, oy) = (mx, my);
            for e in &mouse_evs[..mn] {
                mx = (mx as i32 + e.dx as i32).clamp(0, info.width as i32 - 1) as usize;
                my = (my as i32 + e.dy as i32).clamp(0, info.height as i32 - 1) as usize;
                if e.buttons != mbtn {
                    log_line(&alloc::format!(
                        "[term] кнопки {:#04b} в {}×{}",
                        e.buttons, mx, my
                    ));
                    mbtn = e.buttons;
                }
            }
            // Стереть старое место и нарисовать новое — два маленьких прямоугольника вместо
            // кадра. Стирать надо ДО отрисовки: иначе хвост курсора остаётся на экране.
            if cursor_drawn {
                restore_rect(&view.surface, &info, ox, oy, CUR_W, CUR_H);
            }
            draw_cursor(&info, mx, my, mbtn != 0);
            cursor_drawn = true;
        }

        // ── 1. клавиатура (никогда не блокируемся) ─────────────────────────────────────────
        // В окне клавиши приходят СОБЫТИЯМИ от композитора (Веха 127), на голом экране — байтами
        // из консоли ядра, и там их ещё надо сложить автоматом разбора.
        let events: Vec<KeyEvent> = if out.windowed() {
            core::mem::take(&mut keys_from_win)
        } else {
            let n = sys::read_console_nonblock(&mut keys);
            // «Байты пришли» и «клавиша сложилась» — РАЗНОЕ: начало escape-последовательности
            // событий ещё не даёт, но спать после него нельзя, иначе её хвост подождёт до срока.
            if n > 0 {
                worked = true;
            }
            (0..n).filter_map(|i| decode(&mut scan, keys[i])).collect()
        };
        if !events.is_empty() {
            worked = true;
            for key in events {
                // Веха 167.3 — ВЫДЕЛЕНИЕ С КЛАВИАТУРЫ и копирование. Разбирается ДО всего
                // прочего и мимо схемы аккордов, по той же причине, по какой мимо неё живёт
                // выделение мышью: это собственная работа терминала над своим экраном, а не
                // команда мультиплексору и не байт для программы.
                //
                // `Ctrl+Shift+C` именно с Shift: `Ctrl+C` — это сигнал программе (байт 0x03), и
                // отобрать его у неё нельзя. Тот же довод, по которому вставка живёт на
                // `Ctrl+Shift+V`.
                {
                    let (sh, ct) = (
                        key.mods.contains(ModMask::SHIFT),
                        key.mods.contains(ModMask::CTRL),
                    );
                    let letter = char::from_u32(key.keysym.0)
                        .map(|c| c.to_ascii_lowercase())
                        .unwrap_or('\0');
                    if ct && sh && letter == 'c' {
                        if let Some(text) = sel_text(&sel_cells, view.cols, sel) {
                            if let Some(c) = store_cap() {
                                sys::win::clip_put(c, sys::win::CLIP_TEXT, text.as_bytes());
                            }
                        }
                        continue;
                    }
                    if ct && sh && letter == 'v' {
                        paste_clipboard(&mut panes, focus);
                        redraw = true;
                        continue;
                    }
                    let dir = match key.keysym {
                        Keysym::LEFT => Some((-1i32, 0i32)),
                        Keysym::RIGHT => Some((1, 0)),
                        Keysym::UP => Some((0, -1)),
                        Keysym::DOWN => Some((0, 1)),
                        _ => None,
                    };
                    if let (true, Some((dx, dy))) = (sh && !ct, dir) {
                        // Начинать выделение неоткуда, кроме КУРСОРА: это единственная точка
                        // экрана, про которую человек и программа думают одинаково.
                        let (ac, ar, cc, cr) = sel.unwrap_or_else(|| {
                            let (x, y) = caret_cell(&panes, &rects, focus);
                            (x, y, x, y)
                        });
                        let nc = (cc as i32 + dx).clamp(0, view.cols as i32 - 1) as usize;
                        let nr = (cr as i32 + dy).clamp(0, view.rows as i32 - 1) as usize;
                        sel = Some((ac, ar, nc, nr));
                        // Кадр, по которому потом вычитается текст, обязан быть свежим: с
                        // клавиатуры выделяют, ничего не рисуя, и старая копия соврала бы.
                        sel_cells = compose(&panes, &rects, focus, mode, view.cols, view.rows, &conf, mux);
                        redraw = true;
                        continue;
                    }
                    // Любая другая клавиша СНИМАЕТ выделение: человек вернулся к набору, и
                    // подсветка на экране стала бы просто мусором.
                    //
                    // Кроме САМИХ МОДИФИКАТОРОВ. Нажатие `Shift` приходит отдельным событием
                    // (ядро шлёт его, чтобы окно знало состояние клавиатуры) — и попадало под
                    // это правило РАНЬШЕ, чем стрелка успевала что-то выделить: выделение
                    // умирало в момент нажатия той самой клавиши, которой его строят.
                    let modifier = (0x130..=0x133).contains(&key.keysym.0);
                    if sel.is_some() && !modifier {
                        sel = None;
                        redraw = true;
                    }
                }
                // В окне схема панелей НЕ применяется: `C-a` там ничего не переключает, а уходит
                // в программу как обычный байт. Иначе префикс мультиплексора молча съедал бы
                // аккорд, который человек адресовал шеллу или редактору.
                if !mux {
                    // …кроме БУФЕРА ОБМЕНА (Веха 150). Вставка — единственное, что остаётся за
                    // терминалом и в окне: программа за ним про буфер не знает вовсе, а
                    // `Ctrl+Shift+V` ей ничего не значит (Shift не меняет байт `Ctrl+V`).
                    // Смотрим ту же схему из конфига, но принимаем ровно ОДНО действие: всё
                    // прочее уходит программе, и второго мультиплексора в окне не заводится.
                    let act = ereb_input::translate(&key, &conf.table, Mode::Normal);
                    if matches!(&act, Action::Custom(c) if c == "paste") {
                        paste_clipboard(&mut panes, focus);
                        redraw = true;
                        continue;
                    }
                    for b in encode(&key) {
                        push_input(&mut panes, focus, b);
                    }
                    continue;
                }
                match ereb_input::translate(&key, &conf.table, mode) {
                    Action::EnterMode(m) => {
                        mode = m;
                        redraw = true;
                    }
                    Action::NextPane => {
                        focus = (focus + 1) % panes.len().max(1);
                        mode = Mode::Normal;
                        redraw = true;
                    }
                    Action::Custom(cmd) => {
                        // Команда мультиплексора. Режим сбрасываем всегда: «залипший» режим —
                        // худшее, что бывает с модальным управлением.
                        match cmd.as_str() {
                            // Веха 116 — прокрутка вывода. Шаг в полэкрана: так глаз не теряет
                            // место, а «страница целиком» на длинном выводе перескакивает мимо
                            // нужного. Потолок — длина истории самого грида.
                            "scroll-up" | "scroll-down" | "scroll-top" | "scroll-bottom" => {
                                if let Some(p) = panes.get_mut(focus) {
                                    let page = (view.rows / 2).max(1);
                                    let max = p.grid.scrollback_len();
                                    p.scroll = match cmd.as_str() {
                                        "scroll-up" => (p.scroll + page).min(max),
                                        "scroll-down" => p.scroll.saturating_sub(page),
                                        "scroll-top" => max,
                                        _ => 0,
                                    };
                                }
                            }
                            // Веха 150 — ВСТАВИТЬ из буфера обмена ([`paste_clipboard`]).
                            // Режим панелей после неё сбрасывается, как после любой команды.
                            "paste" => {
                                paste_clipboard(&mut panes, focus);
                            }
                            "split-v" | "split-h" => {
                                let dir = if cmd == "split-v" {
                                    SplitDirection::Vertical
                                } else {
                                    SplitDirection::Horizontal
                                };
                                split(mux, &mut tree, &mut panes, &mut next_id, &mut focus, dir,
                                      view.cols, view.rows, &mut exec_cap, me, &conf);
                                rects = layout_of(&tree, view.cols, view.rows, mux);
                            }
                            "close" => {
                                close_pane(&mut tree, &mut panes, &mut focus);
                                if panes.is_empty() {
                                    sys::write_console("[term] панелей не осталось — выход\n".as_bytes());
                                    sys::exit(0);
                                }
                                rects = layout_of(&tree, view.cols, view.rows, mux);
                                resize_all(&mut panes, &rects);
                            }
                            "quit" => {
                                // Веха 101 — выход из ТЕРМИНАЛА выключает машину: он и есть
                                // shell поколения, после него интерактивного не остаётся, а
                                // машина раньше просто продолжала работать (замечание владельца
                                // по железу). Нет права `power` — как встарь, просто выходим.
                                sys::write_console("[term] выход по команде панелей\n".as_bytes());
                                if let Some(pc) = sys::cap_named("POWER") {
                                    sys::power_off(pc);
                                }
                                sys::exit(0);
                            }
                            // Веха 101 — перечитать конфиг НА ХОДУ. Первый шаг к `switch` без
                            // перезагрузки, и он оказался целиком в userspace: поколение уже
                            // лежит в store, а term умеет его читать. Клавиши и кегль меняются
                            // без ребута; живые панели и их процессы при этом не трогаются.
                            "reload" => {
                                conf = Conf::load();
                                match View::build(&conf, &info) {
                                    Some(v) => {
                                        view = v;
                                        // Кегль мог измениться — значит изменилось ВСЁ, что от
                                        // него зависит: раскладка, гриды панелей, размер кадра.
                                        rects = layout_of(&tree, view.cols, view.rows, mux);
                                        resize_all(&mut panes, &rects);
                                        prev_cells.clear(); // кадр несравним со старым — весь заново
                                    }
                                    // Шрифт не собрался (кегль из конфига негоден) — остаёмся на
                                    // прежнем виде: терминал, погасший из-за опечатки в конфиге,
                                    // нечем было бы починить.
                                    None => sys::write_console(
                                        "[term] конфиг перечитан, но шрифт не построился — вид прежний\n"
                                            .as_bytes(),
                                    ),
                                }
                            }
                            // Сам префикс: отдать его программе (в конфиге — `literal-prefix`).
                            // Байт берём из клавиши, а не из константы: префикс перенастраиваемый.
                            "literal-prefix" => {
                                for b in encode(&key) {
                                    push_input(&mut panes, focus, b);
                                }
                            }
                            // Навигация по направлениям — из `ereb_mux`, а не своим перебором:
                            // «соседняя слева» это геометрия, и она там уже написана.
                            "go-left" | "go-right" | "go-up" | "go-down" => {
                                let dir = match cmd.as_str() {
                                    "go-left" => Direction::Left,
                                    "go-right" => Direction::Right,
                                    "go-up" => Direction::Up,
                                    _ => Direction::Down,
                                };
                                if let Some(id) = neighbor(&rects, panes[focus].id, dir) {
                                    if let Some(i) = panes.iter().position(|p| p.id == id) {
                                        focus = i;
                                    }
                                }
                            }
                            // Действие из конфига, которого мы не знаем: молча ничего. Ронять
                            // терминал из-за опечатки в конфиге нельзя, а сама опечатка ловится
                            // раньше — на сборке поколения (`rebuild` проверяет форму записи).
                            _ => {}
                        }
                        mode = Mode::Normal;
                        redraw = true;
                    }
                    // Не перехвачено — байты уходят программе в панели как есть.
                    _ => {
                        for b in encode(&key) {
                            push_input(&mut panes, focus, b);
                        }
                    }
                }
            }
        }

        // ── 2. вывод и запросы ввода от детей ──────────────────────────────────────────────
        while let Some(m) = sys::try_recv(&mut msg) {
            worked = true;
            redraw |= handle(&mut panes, &m, &msg);
        }

        // ── 3. отдать накопленный ввод тем, кто его ждёт ───────────────────────────────────
        // Веха 223.7 — ВИД ОТВЕТА вперёд байтов: человек нажал Ctrl+C не затем, чтобы его
        // услышали после следующей строки. Байты при этом НЕ теряются — они ждут в ящике.
        for p in panes.iter_mut() {
            if p.pending_read.is_none() {
                continue;
            }
            if p.intr {
                p.intr = false;
                sys::reply(p.pending_read.take().unwrap(), &[stdio::IN_INTERRUPTED]);
                worked = true;
            } else if p.resized {
                p.resized = false;
                sys::reply(p.pending_read.take().unwrap(), &[stdio::IN_RESIZED]);
                worked = true;
            } else if !p.inbox.is_empty() {
                let take = p.inbox.len().min(p.pending_want.max(1));
                let mut rep = Vec::with_capacity(take + 1);
                rep.push(stdio::IN_BYTES);
                rep.extend_from_slice(&p.inbox[..take]);
                sys::reply(p.pending_read.take().unwrap(), &rep);
                p.inbox.drain(..take);
                // Шелл снова читает строку — значит прошлое прерывание отработало.
                p.intr_count = 0;
                worked = true;
            }
        }

        // ── 4. умершие дети ────────────────────────────────────────────────────────────────
        for i in 0..panes.len() {
            if let Some(pid) = panes[i].child {
                if let Wait::Exited(_) = sys::wait(pid, true) {
                    let pane = &mut panes[i];
                    pane.child = None;
                    let note = sys::i18n::t("[процесс завершился — Ctrl-A x закрыть панель]");
                    pane.parser.advance(&mut pane.grid, b"\r\n\x1b[1;31m");
                    pane.parser.advance(&mut pane.grid, note.as_bytes());
                    pane.parser.advance(&mut pane.grid, b"\x1b[0m\r\n");
                    redraw = true;
                    worked = true;
                }
            }
        }

        // ── 5. кадр ────────────────────────────────────────────────────────────────────────
        //
        // Не чаще, чем экран умеет показать (Веха 120.3). Раньше кадр собирался на КАЖДОЕ
        // сообщение от ребёнка — то есть на каждую строку вывода. Программа и терминал ходят
        // тут в лад: шелл пишет строку и ждёт ответа, мы отвечаем и рисуем, он пишет следующую —
        // так `help` из тридцати строк давал тридцать кадров подряд. А кадр при прокрутке стоит
        // ВСЕГО окна (900×496×4 ≈ 1,8 МБ: содержимое уехало вверх, изменились все строки),
        // и это ещё хэш BLAKE3 по каждому мегабайту в ядре. Отсюда «help печатает по три строки
        // с паузами» и нехватка памяти после десятка таких кадров.
        //
        // Порог маленький: набранная буква обязана появляться мгновенно, а вот поток вывода
        // незачем показывать чаще, чем его успевает прочесть глаз.
        let now = sys::monotonic_ns();
        if redraw && now.saturating_sub(last_paint) < FRAME_NS && !panes.is_empty() {
            // Кадр отложен — но спать до срока нельзя: рисовать придётся нам самим.
            redraw = true;
        } else if redraw {
            last_paint = now;
            let cells = compose(&panes, &rects, focus, mode, view.cols, view.rows, &conf, mux);
            // Прокрутка: если кадр — это прежний, уехавший вверх, композитор сдвинет свою копию
            // сам, а мы пришлём только освободившиеся строки. Сдвигаем и `prev_cells` — тогда
            // `dirty_rows` ниже сама увидит ровно новое (Веха 120.3).
            let mut scrolled: Option<(usize, usize)> = None;
            if out.windowed() {
                if let Some((dy, start, run)) =
                    detect_scroll(&prev_cells, &cells, view.cols, view.rows)
                {
                    let ch = view.cell_h();
                    // Сдвигаем ОБЕ копии кадра — буфер окна и свою поверхность — и только
                    // если сдвинулись обе, верим памяти о прошлом кадре. Иначе копии
                    // расходятся: окно уехало, поверхность нет, а `dirty_rows` сравнивает с
                    // памятью и честно говорит «не изменилось» — внизу остаётся старая полоса
                    // до следующего касания. Владелец это и видел: такт прокрутки показывает
                    // три прежние строки, следующий такт их заменяет.
                    let moved = out.scroll_up(&info, start * ch, (start + dy) * ch, run * ch)
                        && view.surface.scroll_up(
                            (start * ch) as u32,
                            ((start + dy + run) * ch) as u32,
                            (dy * ch) as u32,
                        );
                    if moved {
                        // Где прокрутили — скажем композитору ПОСЛЕ того, как нарисуем новые
                        // строки: иначе он покажет кадр с уехавшим текстом и старым низом.
                        scrolled = Some((start * ch, (start + run) * ch));
                        // Тот же сдвиг в своей памяти прошлого кадра — тогда `dirty_rows` ниже
                        // увидит ровно то, что ДЕЙСТВИТЕЛЬНО новое.
                        prev_cells.copy_within(
                            (start + dy) * view.cols..(start + dy + run) * view.cols,
                            start * view.cols,
                        );
                        // Веха 169 — и ВЫДЕЛЕНИЕ едет вместе с текстом. Считается оно в строках
                        // кадра, а кадр только что уехал вверх: без этой поправки подсветка
                        // оставалась висеть на прежних строках, под которыми уже другие слова.
                        // Пиксели подсветки при этом уехали вместе со всем остальным (`scroll_up`
                        // двигает готовый кадр), то есть на экране она УЖЕ на новом месте — здесь
                        // за ней догоняет наша память о ней.
                        //
                        // Строка, уехавшая за верх кадра, выделение снимает целиком: держаться ему
                        // больше не за что, а половина выделения — это ложь о том, что скопируется.
                        if let Some((ac, ar, cc, cr)) = sel {
                            let move_row = |r: usize| -> Option<usize> {
                                if r < start {
                                    Some(r)
                                } else if r >= start + dy && r < start + dy + run {
                                    Some(r - dy)
                                } else {
                                    None
                                }
                            };
                            sel = match (move_row(ar), move_row(cr)) {
                                (Some(a), Some(c)) => Some((ac, a, cc, c)),
                                _ => None,
                            };
                        }
                    }
                }
            }
            let mut dirty = dirty_rows(&prev_cells, &cells, view.cols, view.rows);
            // Веха 167.2 — строки ПОДСВЕТКИ считаются изменившимися, даже если знаки в них те
            // же: подсветку рисуем поверх готовых пикселей, а перерисовываются только грязные
            // строки. Берём и прошлые тоже — иначе снятая подсветка осталась бы на экране.
            {
                let rows_of = |sel: Option<(usize, usize, usize, usize)>| match sel {
                    Some((_, ar, _, cr)) => (ar.min(cr), ar.max(cr)),
                    None => (usize::MAX, 0),
                };
                let (a0, a1) = rows_of(sel);
                let (b0, b1) = sel_rows_prev;
                for (lo, hi) in [(a0, a1), (b0, b1)] {
                    if lo == usize::MAX {
                        continue;
                    }
                    for y in lo..=hi.min(view.rows.saturating_sub(1)) {
                        if !dirty.contains(&y) {
                            dirty.push(y);
                        }
                    }
                }
                sel_rows_prev = if sel.is_some() { (a0, a1) } else { (usize::MAX, 0) };
                dirty.sort_unstable();
            }
            // Веха 230.5 — строки под КАРТИНКАМИ. Текста в них могло и не смениться (картинка
            // приехала или уехала, а знаки под ней те же), и без этой добавки показ не попал бы
            // на экран вовсе — грязные строки считаются по знакам.
            {
                let mut push: Vec<usize> = Vec::new();
                for pane in panes.iter_mut() {
                    if !pane.pics_dirty {
                        continue;
                    }
                    pane.pics_dirty = false;
                    let Some(area) = rects.iter().find(|r| r.id == pane.id).map(|r| r.area) else {
                        continue;
                    };
                    for pl in pane.places.iter() {
                        for k in 0..pl.rows {
                            let y = area.row as usize + pl.row + k;
                            if y < view.rows {
                                push.push(y);
                            }
                        }
                    }
                    // Убранная картинка оставляет за собой чужие пиксели: строки, где она была,
                    // надо перерисовать знаками. Проще всего — пометить всю панель.
                    if pane.places.is_empty() {
                        for y in area.row as usize..(area.row as usize + area.rows as usize).min(view.rows) {
                            push.push(y);
                        }
                    }
                }
                if !push.is_empty() {
                    for y in push {
                        if !dirty.contains(&y) {
                            dirty.push(y);
                        }
                    }
                    dirty.sort_unstable();
                }
            }
            // Кадр, по которому выделение вычитывается при отпускании кнопки, — ЭТОТ. Копия
            // только ПОКА ВЫДЕЛЯЮТ: без выделения это шестьдесят килобайт на каждый кадр
            // вывода, то есть плата за то, чем никто не пользуется.
            if sel.is_some() {
                sel_cells = cells.clone();
            }
            if !dirty.is_empty() {
                // Рисуем И переносим ТОЛЬКО изменившиеся строки. Раньше отрисовка шла по всему
                // кадру «потому что RAM дешёвая» — оценка оказалась неверной: 116×36 знакомест
                // по ~2000 пиксельных операций и есть та медлительность, которую видно на
                // железе (в gen1 консоль ядра красит лишь изменившиеся ячейки — и она мгновенна).
                view.renderer.paint_cells_rows(
                    &cells, view.cols, view.rows, &mut view.cache, &mut view.surface, &dirty,
                );
                let ch = view.cell_h();
                // Подсветка — ИНВЕРСИЕЙ поверх готовых пикселей: у ячейки свои цвета (фон,
                // жирность, курсор), и красить её «цветом выделения» значило бы стирать их.
                // Инверсия читается на любом фоне и ничего не теряет.
                if sel.is_some() {
                    let m = view.renderer.metrics();
                    let cw = m.width.max(1) as usize;
                    for &y in &dirty {
                        if let Some((from, to)) = sel_span(sel, y, view.cols) {
                            view.surface.fill_rect(
                                ereb_render::Rect {
                                    x: (from * cw) as i32,
                                    y: (y * ch) as i32,
                                    w: ((to - from) * cw) as u32,
                                    h: ch as u32,
                                },
                                ereb_render::Rgb::new(255, 255, 255),
                                ereb_render::BlendMode::Invert,
                            );
                        }
                    }
                }
                // Веха 230.5 — КАРТИНКИ поверх знаков. Поверх, а не вместо: ячейки под
                // картинкой остаются обычными ячейками грида (курсор по ним ходит, текст в них
                // пишется), и спорить с ними незачем — кто нарисован последним, тот и виден.
                for pane in panes.iter() {
                    if pane.places.is_empty() {
                        continue;
                    }
                    let Some(area) = rects.iter().find(|r| r.id == pane.id).map(|r| r.area) else {
                        continue;
                    };
                    let cw = view.renderer.metrics().width.max(1) as usize;
                    for pl in pane.places.iter() {
                        let y0 = area.row as usize + pl.row;
                        // Рисуем, только если хоть одна строка картинки перерисовывалась:
                        // иначе она и так цела на поверхности.
                        if !(y0..y0 + pl.rows).any(|y| dirty.contains(&y)) {
                            continue;
                        }
                        view.surface.blit_rgba(
                            ereb_render::Rect {
                                x: ((area.col as usize + pl.col) * cw) as i32,
                                y: (y0 * ch) as i32,
                                w: pl.pw,
                                h: pl.ph,
                            },
                            &pl.px,
                            // Прозрачность картинки уважаем: PNG с альфой ложится на фон
                            // терминала, а не на чёрный квадрат.
                            ereb_render::BlendMode::AlphaBlend,
                        );
                    }
                }
                for &y in &dirty {
                    blit_rows(&view.surface, &info, out.base(), y * ch,
                              ((y + 1) * ch).min(info.height));
                }
                // Кадр мог затереть курсор — вернуть его поверх (Веха 115). В ОКНЕ курсора
                // не рисуем вовсе: он принадлежит композитору и живёт поверх всех окон.
                if cursor_drawn && !out.windowed() {
                    draw_cursor(&info, mx, my, mbtn != 0);
                }
                // Композитору отдаём СПЛОШНЫЕ УЧАСТКИ изменившихся строк, каждый своим
                // прямоугольником.
                //
                // Здесь была одна полоса «от первой изменившейся до последней» — и она стоила
                // паники ядра (Веха 120.3). Типичный кадр меняет ДВЕ строки далеко друг от
                // друга: ту, куда напечатали, и статус-бар внизу. Полоса между ними — это всё
                // окно: 900×496×4 ≈ 1,79 МБ на каждую строчку вывода. Отсюда и «help печатает
                // по три строки с паузами», и нехватка памяти после десятка кадров.
                if out.windowed() {
                    match scrolled {
                        // БЫЛА ПРОКРУТКА — объявляем ОДНОЙ областью: сдвинутая полоса плюс всё
                        // новое. Двумя объявлениями композитор показывает два кадра, и глаз
                        // видит рассинхрон: сперва сменились три нижние строки, потом уехало
                        // остальное. Кадр у прокрутки один, значит и область одна.
                        Some((sy0, sy1)) => {
                            let mut y0 = sy0;
                            let mut y1 = sy1;
                            if let (Some(&f), Some(&l)) = (dirty.first(), dirty.last()) {
                                y0 = y0.min(f * ch);
                                y1 = y1.max((l + 1) * ch);
                            }
                            out.present_rows(&info, y0, y1.min(info.height));
                        }
                        // Обычный вывод: по полосам подряд идущих строк. Одна область «от
                        // первой до последней» захватила бы весь экран — строку вывода и
                        // статус-бар внизу, то есть всё между ними.
                        None => {
                            let mut i = 0;
                            while i < dirty.len() {
                                let first = dirty[i];
                                let mut last = first;
                                while i + 1 < dirty.len() && dirty[i + 1] == last + 1 {
                                    i += 1;
                                    last = dirty[i];
                                }
                                i += 1;
                                out.present_rows(
                                    &info,
                                    first * ch,
                                    ((last + 1) * ch).min(info.height),
                                );
                            }
                        }
                    }
                }
            }
            prev_cells = cells;
            redraw = false;
        }

        // Спать только когда делать нечего — и коротко: клавиатура нас не разбудит, потому что
        // ждём мы на IPC. Осознанный компромисс: единого «ждать клавишу ИЛИ сообщение» в ядре
        // пока нет (записано долгом).
        if !worked {
            // Сообщение, пришедшее ВО СНЕ, обязано быть обработано здесь же. Выбросить его
            // нельзя: вместе с ним теряется одноразовое reply-право, и вызвавший ребёнок висит
            // навсегда — молча, без единой ошибки. Ровно на этом веха и споткнулась.
            // Веха 103 — спим до СОБЫТИЯ, а не по короткому таймеру: пробуждение по клавише
            // появилось в ядре (`recv_console`), и реактор наконец ждёт оба своих источника
            // сразу. Срок остался страховкой — на случай событий, о которых ядро нас не будит.
            // Отложенный кадр обязан состояться: спим не до события, а до срока отрисовки —
            // иначе последняя строка вывода висела бы ненарисованной до следующего нажатия.
            // Веха 139.3 — срок в НАНОСЕКУНДАХ: обёртка брала тики, и «5» с «200» означали здесь
            // не миллисекунды, а такты TSC. Терминал, как и композитор, вместо сна опрашивал.
            let wait = if redraw { 5_000_000 } else { 200_000_000 };
            if let Some(m) = sys::recv_console(&mut msg, wait) {
                redraw |= handle(&mut panes, &m, &msg);
            }
        }
    }
}

/// Обработать одно сообщение от ребёнка. Возвращает `true`, если кадр надо перерисовать.
///
/// Вынесено отдельно НЕ ради красоты: принимать сообщения приходится в двух местах — в опросе
/// и при пробуждении из сна, — и разошедшиеся копии этой обработки означали бы потерянные
/// reply-права и повисших детей.
fn handle(panes: &mut [Pane], m: &sys::Message, buf: &[u8]) -> bool {
    let who = owner_pane(panes, m.sender);
    match who {
        Some(i) if m.op == stdio::OP_STDOUT => {
            let len = m.len.min(buf.len());
            let pane = &mut panes[i];
            // Сколько истории было ДО вывода: если человек листает, вьюпорт обязан остаться на
            // месте, а не уезжать под новыми строками. Классическое поведение терминала —
            // и единственное, при котором чтение длинного лога вообще возможно.
            let before = pane.grid.scrollback_len();
            // Перевод строки: программы шлют голый `\n`, а грид (как и любой терминал) ждёт
            // CR+LF — иначе строка опускается, НЕ возвращая курсор, и вывод идёт лесенкой
            // вправо. В Unix это делает драйвер tty (ONLCR); у нас драйвера нет, поэтому
            // трансляция здесь — терминал и есть её законное место.
            // Веха 228.3 — в журнал сеанса уходит ТО ЖЕ, что в грид, кусок в кусок (включая
            // подставленный `\r`): журнал — это запись для ПОВТОРА, и разойтись с тем, что
            // видел человек, он не имеет права.
            //
            // Первая редакция писала сюда только `&buf[from..len]` — то есть хвост после
            // последнего перевода строки, а всё, что выше, молча пропадало. Поймано не глазом,
            // а чтением самого объекта в store: в записи не было приветствия шелла.
            // Веха 230.5 — КАРТИНКИ приезжают APC-последовательностью (`ESC _ G … ESC \`), а
            // наш разборщик VT её ГЛОТАЕТ: `vte` доводит состояние `SosPmApcString` до конца и
            // не отдаёт наружу ни байта. Поэтому поток делится ЗДЕСЬ, до разборщика: куски APC
            // уходят в `kitty_apc`, всё остальное — прежним путём.
            //
            // Делить до `vte`, а не чинить `vte`, — решение осознанное: он чужой и вендоренный
            // ради воспроизводимой сборки, а форк чужого крейта стоит дороже сорока строк
            // расщепителя.
            for (chunk, is_apc) in split_apc(pane, &buf[..len]) {
                if is_apc {
                    kitty_apc(pane, &chunk);
                    continue;
                }
                let mut from = 0usize;
                for at in 0..chunk.len() {
                    if chunk[at] == b'\n' && (at == 0 || chunk[at - 1] != b'\r') {
                        pane.parser.advance(&mut pane.grid, &chunk[from..at]);
                        pane.parser.advance(&mut pane.grid, b"\r\n");
                        pane.out_log.extend_from_slice(&chunk[from..at]);
                        pane.out_log.extend_from_slice(b"\r\n");
                        from = at + 1;
                    }
                }
                pane.parser.advance(&mut pane.grid, &chunk[from..]);
                pane.out_log.extend_from_slice(&chunk[from..]);
                // Экран стёрли — картинкам на нём делать нечего. Ловим последовательность в
                // потоке, а не спрашиваем грид: знать, что `ESC[2J` случилось, кроме нас
                // некому, а картинка, пережившая `clear`, — это мусор поверх чистого экрана.
                if has_clear(&chunk) {
                    pane.places.clear();
                    pane.pics_dirty = true;
                }
            }
            if pane.out_log.len() > HIST_MAX {
                let extra = pane.out_log.len() - HIST_MAX;
                let slice = pane.out_log[extra..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(pane.out_log.len(), |k| extra + k + 1);
                pane.out_log.drain(..slice);
            }
            let grown = pane.grid.scrollback_len().saturating_sub(before);
            if pane.scroll > 0 {
                pane.scroll = (pane.scroll + grown).min(pane.grid.scrollback_len());
            }
            // Текст уехал вверх — картинки едут с ним. Уехавшие за верх забываем: в истории
            // мы их не храним (грид хранит знаки, а не пиксели), и делать вид, что прокрутка
            // назад их вернёт, было бы обманом.
            if grown > 0 && !pane.places.is_empty() {
                // Уехавшую за верх ЗАБЫВАЕМ целиком, а не прижимаем к нулевой строке.
                //
                // Прижимали — и картинка оставалась висеть в первых строках поверх бегущего
                // текста (видно было на `help`: вывод уехал вверх, а клетчатая проба осталась
                // на месте). Половину картинки показать нечем: в истории у нас знаки, пиксели
                // в неё не кладутся, и честнее убрать, чем врать обрезком.
                pane.places.retain(|p| p.row >= grown);
                for p in pane.places.iter_mut() {
                    p.row -= grown;
                }
                pane.places.retain(|p| p.row < pane.grid.rows());
                pane.pics_dirty = true;
            }
            sys::reply(m.reply_cap, &[]);
            true
        }
        Some(i) if m.op == stdio::OP_WINSIZE => {
            // Размер панели в знакоместах — программе нужно знать, куда она рисует.
            let (c, r) = (panes[i].grid.cols() as u16, panes[i].grid.rows() as u16);
            let mut rep = [0u8; 4];
            rep[..2].copy_from_slice(&c.to_le_bytes());
            rep[2..].copy_from_slice(&r.to_le_bytes());
            sys::reply(m.reply_cap, &rep);
            false
        }
        Some(i) if m.op == stdio::OP_STDIN => {
            // Отложенный ответ: держим право до появления клавиш (как в net-srv).
            panes[i].pending_read = Some(m.reply_cap);
            // Сколько ребёнок может принять — из запроса; пустой запрос значит старого клиента.
            let want = if m.len >= 4 {
                u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize
            } else {
                stdio::CHUNK
            };
            // Веха 223.7 — на единицу меньше: ответ теперь начинается с ВИДА (один байт), и
            // целый `CHUNK` байтов сверх него перерос бы согласованный размер посылки.
            panes[i].pending_want = want.clamp(1, stdio::CHUNK - 1);
            false
        }
        // Чужой или непонятный запрос — ответить пусто, а не молчать: молчание повесило бы
        // вызвавшего навсегда.
        _ => {
            sys::reply(m.reply_cap, &[]);
            false
        }
    }
}

// ── КАРТИНКИ В ТЕРМИНАЛЕ: протокол Kitty (Веха 230.5) ───────────────────────────────────────
//
// Просьба владельца от 14.10: «отображение изображений… китиграфикпротокол нам нужен». Протокол
// выбран им же и не случайно: это тот, который понимают chafa, timg, kitten icat и прочее
// готовое, — то есть картинка в нашем терминале будет работать и у чужих программ, если они
// однажды приедут.
//
// Поддержано ровно то, чем картинку ПОКАЗЫВАЮТ, и ни байтом больше:
//
//   a=T       — принять и сразу показать (других действий не делаем);
//   a=d       — убрать показанное;
//   f=24|32   — пиксели как есть, RGB или RGBA;
//   s=,v=     — размер в пикселях (для сырых пикселей обязателен);
//   c=,r=     — во сколько знакомест вписать (масштаб ближайшим соседом);
//   m=0|1     — продолжение следует: картинка едет кусками по нескольку килобайт;
//   i=        — номер картинки, чтобы показать принятую ещё раз.
//
// Чего НЕТ и почему: `f=100` (PNG внутри протокола) — декодер есть у программы-отправителя
// (`icat` берёт его из `void-img`), и тащить его в терминал значило бы держать две копии
// решения «чем разжимать картинки». `t=f` (картинка файлом) — терминалу пришлось бы читать
// чужие файлы своим правом, то есть обходить сужение прав ровно там, где оно и заведено.

/// Где расщепитель APC остановился. Состояние живёт в панели, потому что кусок вывода может
/// оборваться где угодно — хост отдаёт столько байт, сколько накопилось, и на границы
/// последовательностей не смотрит.
///
/// Первая редакция держала только накопитель и искала `ESC \` ПАРОЙ БАЙТ внутри одного куска.
/// Этого хватало ровно до первой настоящей картинки: данные едут кусками по 4 КиБ, стык
/// приходится куда попало, и разорванный пополам конец не находился НИКОГДА. Снаружи это
/// выглядело как зависший терминал на ста процентах процессора.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ApcSt {
    /// Обычный поток.
    Idle,
    /// Видели `ESC` в обычном потоке — ждём, окажется ли он началом APC.
    SawEsc,
    /// Внутри APC, копим тело.
    In,
    /// Внутри APC видели `ESC` — ждём `\` (конец) или продолжения тела.
    InEsc,
}

/// Разложить поток ребёнка на куски: обычные байты и тела APC-последовательностей.
fn split_apc(pane: &mut Pane, buf: &[u8]) -> Vec<(Vec<u8>, bool)> {
    let mut out: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut plain: Vec<u8> = Vec::new();
    for &b in buf {
        match pane.apc_st {
            ApcSt::Idle => {
                if b == 0x1b {
                    pane.apc_st = ApcSt::SawEsc;
                } else {
                    plain.push(b);
                }
            }
            ApcSt::SawEsc => {
                if b == b'_' {
                    // Началась APC: всё обычное до неё отдаём разборщику VT как есть.
                    if !plain.is_empty() {
                        out.push((core::mem::take(&mut plain), false));
                    }
                    pane.apc = Some(Vec::new());
                    pane.apc_st = ApcSt::In;
                } else {
                    // Не APC — значит обычная escape-последовательность: `ESC` возвращаем на
                    // место, иначе разборщик VT получит обрубок и покажет мусор.
                    plain.push(0x1b);
                    if b == 0x1b {
                        pane.apc_st = ApcSt::SawEsc; // два ESC подряд: второй ещё в игре
                    } else {
                        plain.push(b);
                        pane.apc_st = ApcSt::Idle;
                    }
                }
            }
            ApcSt::In => {
                if b == 0x1b {
                    pane.apc_st = ApcSt::InEsc;
                } else if let Some(acc) = pane.apc.as_mut() {
                    acc.push(b);
                }
            }
            ApcSt::InEsc => {
                if b == b'\\' {
                    out.push((pane.apc.take().unwrap_or_default(), true));
                    pane.apc_st = ApcSt::Idle;
                } else if let Some(acc) = pane.apc.as_mut() {
                    // `ESC` внутри тела — часть тела (так бывает у чужих APC); возвращаем его.
                    acc.push(0x1b);
                    if b == 0x1b {
                        pane.apc_st = ApcSt::InEsc;
                    } else {
                        acc.push(b);
                        pane.apc_st = ApcSt::In;
                    }
                }
            }
        }
    }
    if !plain.is_empty() {
        out.push((plain, false));
    }
    out
}

/// Есть ли в куске очистка экрана (`ESC[2J` / `ESC[3J`, в том числе с параметрами перед ней).
fn has_clear(chunk: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < chunk.len() {
        if chunk[i] == 0x1b && chunk[i + 1] == b'[' {
            let mut j = i + 2;
            while j < chunk.len() && (chunk[j].is_ascii_digit() || chunk[j] == b';') {
                j += 1;
            }
            if j < chunk.len() && chunk[j] == b'J' {
                let p = &chunk[i + 2..j];
                if p == b"2" || p == b"3" {
                    return true;
                }
            }
            i = j.max(i + 2);
        } else {
            i += 1;
        }
    }
    false
}

/// Разобрать тело APC. Нас интересует только то, что начинается с `G` — графика Kitty.
fn kitty_apc(pane: &mut Pane, body: &[u8]) {
    let Some(body) = body.strip_prefix(b"G") else { return };
    // Тело: `ключ=значение,…;данные`. Точка с запятой может и отсутствовать (команда без данных).
    let (ctrl, data) = match body.iter().position(|&b| b == b';') {
        Some(k) => (&body[..k], &body[k + 1..]),
        None => (body, &[][..]),
    };
    // Продолжение многокускового запроса: управляющая часть была у первого куска.
    let first = pane.pic_ctrl.is_none();
    if first {
        pane.pic_ctrl = Some(ctrl.to_vec());
        pane.pic_data.clear();
    }
    pane.pic_data.extend_from_slice(data);
    let more = key(ctrl, b'm').unwrap_or(0) == 1;
    if more {
        return; // ждём остальные куски
    }
    let ctrl = pane.pic_ctrl.take().unwrap_or_default();
    let data = core::mem::take(&mut pane.pic_data);
    kitty_command(pane, &ctrl, &data);
}

/// Числовое значение ключа управляющей части (`s=640` → 640).
fn key(ctrl: &[u8], name: u8) -> Option<u32> {
    for field in ctrl.split(|&b| b == b',') {
        if field.len() >= 2 && field[0] == name && field[1] == b'=' {
            return core::str::from_utf8(&field[2..]).ok()?.trim().parse().ok();
        }
    }
    None
}

/// Буквенное значение ключа (`a=T` → `T`).
fn letter(ctrl: &[u8], name: u8) -> Option<u8> {
    for field in ctrl.split(|&b| b == b',') {
        if field.len() == 3 && field[0] == name && field[1] == b'=' {
            return Some(field[2]);
        }
    }
    None
}

/// Исполнить собранную команду графики.
fn kitty_command(pane: &mut Pane, ctrl: &[u8], data: &[u8]) {
    match letter(ctrl, b'a').unwrap_or(b'T') {
        b'd' => {
            pane.places.clear();
            pane.pics_dirty = true;
            return;
        }
        b'T' | b'p' => {}
        other => {
            log_line(&alloc::format!("[term] картинка: действие '{}' не поддержано", other as char));
            return;
        }
    }
    let id = key(ctrl, b'i').unwrap_or(0);
    // Показать принятую раньше (`a=p,i=N`) — данных при этом нет.
    if data.is_empty() && pane.pics.iter().any(|p| p.id == id) {
        return place_pic(pane, id, key(ctrl, b'c'), key(ctrl, b'r'));
    }
    let (Some(w), Some(h)) = (key(ctrl, b's'), key(ctrl, b'v')) else {
        log_line("[term] картинка: нет размера (нужны s= и v=)");
        return;
    };
    let format = key(ctrl, b'f').unwrap_or(32);
    if format != 24 && format != 32 {
        log_line(&alloc::format!(
            "[term] картинка: формат {format} не поддержан — шлите сырые пиксели (f=24 или f=32)"
        ));
        return;
    }
    use base64ct::Encoding;
    let Ok(raw) = base64ct::Base64::decode_vec(core::str::from_utf8(data).unwrap_or("")) else {
        log_line("[term] картинка: данные не base64");
        return;
    };
    let step = if format == 24 { 3 } else { 4 };
    let needed = w as usize * h as usize * step;
    if raw.len() < needed {
        log_line(&alloc::format!(
            "[term] картинка: данных {} из {needed} — показывать нечего",
            raw.len()
        ));
        return;
    }
    // Внутри держим RGBA: `blit_rgba` ждёт именно его, а перекладывать на каждом кадре дороже,
    // чем один раз при приёме.
    let px = if format == 32 {
        raw
    } else {
        let mut v = Vec::with_capacity(w as usize * h as usize * 4);
        for p in raw.chunks_exact(3) {
            v.extend_from_slice(&[p[0], p[1], p[2], 255]);
        }
        v
    };
    pane.pics.retain(|p| p.id != id);
    // Потолок на память картинок: терминал не альбом, а в памяти у нас куча процесса.
    while pane.pics.iter().map(|p| p.px.len()).sum::<usize>() + px.len() > PICS_MAX {
        if pane.pics.is_empty() {
            break;
        }
        let gone = pane.pics.remove(0).id;
        pane.places.retain(|p| p.pic != gone);
    }
    pane.pics.push(Pic { id, w, h, px });
    place_pic(pane, id, key(ctrl, b'c'), key(ctrl, b'r'));
}

/// Показать картинку в текущем знакоместе курсора.
fn place_pic(pane: &mut Pane, id: u32, cols: Option<u32>, rows: Option<u32>) {
    let Some(pic) = pane.pics.iter().find(|p| p.id == id) else { return };
    // Размер в знакоместах: сказанный отправителем либо посчитанный от пикселей. Клетку знаем
    // мы, а не он, — поэтому считать её долю правильно здесь.
    let (cw, ch) = (CELL_W.load(Ordering::Relaxed), CELL_H.load(Ordering::Relaxed));
    let cols = cols.unwrap_or_else(|| pic.w.div_ceil(cw)).max(1) as usize;
    let rows = rows.unwrap_or_else(|| pic.h.div_ceil(ch)).max(1) as usize;
    let (col, row) = (pane.grid.cursor().col, pane.grid.cursor().row);
    let cols = cols.min(pane.grid.cols().saturating_sub(col)).max(1);
    let rows = rows.min(pane.grid.rows().saturating_sub(row)).max(1);
    // Подгоняем ближайшим соседом: картинка в терминале — это иллюстрация в тексте, и
    // билинейная гладкость ей не нужна, а лишний код и время — нужны ещё меньше.
    let (pw, ph) = (cols as u32 * cw, rows as u32 * ch);
    let mut px = alloc::vec![0u8; pw as usize * ph as usize * 4];
    for y in 0..ph as usize {
        let sy = (y as u64 * pic.h as u64 / ph as u64).min(pic.h as u64 - 1) as usize;
        for x in 0..pw as usize {
            let sx = (x as u64 * pic.w as u64 / pw as u64).min(pic.w as u64 - 1) as usize;
            let si = (sy * pic.w as usize + sx) * 4;
            let di = (y * pw as usize + x) * 4;
            px[di..di + 4].copy_from_slice(&pic.px[si..si + 4]);
        }
    }
    pane.places.retain(|p| !(p.col == col && p.row == row));
    pane.places.push(Place { pic: id, col, row, rows, px, pw, ph });
    pane.pics_dirty = true;
    // Курсор уводим ПОД картинку: иначе следующая строка вывода ляжет поверх неё, и человек
    // решит, что терминал сломался. Так же ведут себя kitty и chafa.
    for _ in 0..rows {
        pane.parser.advance(&mut pane.grid, b"\r\n");
    }
}

/// Чья это панель. Отправитель может быть не самим шеллом панели, а тем, кого шелл запустил:
/// право на наш эндпоинт наследуется вглубь, и пишет нам ВНУК под своим номером процесса.
///
/// Это была настоящая пропажа (Веха 114): пока владелец искался сравнением «отправитель ==
/// ребёнок панели», вывод всего, что запущено из шелла, молча уходил в никуда — `pkg update`
/// отработал десять минут и не показал ни строки. Поднимаемся по родителям (`SYS_PARENT`) с
/// потолком: цепочка процессов конечна, а бесконечный цикл в реакторе терминала — это
/// зависшая система.
fn owner_pane(panes: &[Pane], sender: usize) -> Option<usize> {
    const MAX_DEPTH: usize = 16;
    let mut pid = sender;
    for _ in 0..MAX_DEPTH {
        if let Some(i) = panes.iter().position(|p| p.child == Some(pid)) {
            return Some(i);
        }
        pid = sys::parent_of(pid)?;
    }
    None
}

/// Завести панель: грид под её размер плюс запущенный в ней шелл с нашим stdio.
fn new_pane(id: PaneId, rects: &[PaneRect], exec_cap: &mut usize, me: usize, conf: &Conf) -> Pane {
    let (w, h) = rect_size(rects, id);
    let child = spawn_shell(exec_cap, me, conf);
    let mut pane = Pane {
        id,
        grid: Grid::new(w, h),
        parser: vte::Parser::new(),
        child,
        pending_read: None,
        pending_want: 0,
        out_log: Vec::new(),
        intr: false,
        resized: false,
        intr_count: 0,
        inbox: Vec::new(),
        scroll: 0,
        pics: Vec::new(),
        places: Vec::new(),
        apc: None,
        apc_st: ApcSt::Idle,
        pic_ctrl: None,
        pic_data: Vec::new(),
        pics_dirty: false,
    };
    if child.is_none() {
        let msg = sys::i18n::t("[не удалось запустить шелл]");
        pane.parser.advance(&mut pane.grid, b"\x1b[1;31m");
        pane.parser.advance(&mut pane.grid, msg.as_bytes());
        pane.parser.advance(&mut pane.grid, b"\x1b[0m\r\n");
    }
    pane
}

/// Запустить шелл, подобрав право на запуск. Найденное запоминается — перебирать на каждую
/// панель незачем.
fn spawn_shell(exec_cap: &mut usize, me: usize, conf: &Conf) -> Option<usize> {
    let (prog, args) = (&conf.shell[..], &conf.shell_args[..]);
    if *exec_cap != sys::NO_CAP {
        return sys::spawn_with_stdio(*exec_cap, prog, args, me);
    }
    // Веха 99.1: сперва спрашиваем право ПО ИМЕНИ — так порядок токенов в конфиге перестал
    // что-либо значить. Перебор остался запасным путём для старых конфигов без имён.
    if let Some(c) = sys::cap_named("STORE") {
        if let Some(pid) = sys::spawn_with_stdio(c, prog, args, me) {
            *exec_cap = c;
            return Some(pid);
        }
    }
    for i in 0..8 {
        let c = sys::start_cap(i);
        if c == sys::NO_CAP {
            continue;
        }
        if let Some(pid) = sys::spawn_with_stdio(c, prog, args, me) {
            *exec_cap = c;
            return Some(pid);
        }
    }
    None
}

/// Разбить фокусную панель и завести в новой половине ещё один шелл.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn split(
    mux: bool,
    tree: &mut SplitTree, panes: &mut Vec<Pane>, next_id: &mut usize, focus: &mut usize,
    dir: SplitDirection, cols: usize, rows: usize, exec_cap: &mut usize, me: usize, conf: &Conf,
) {
    if panes.is_empty() {
        return;
    }
    let target = panes[*focus].id;
    let fresh = PaneId(*next_id);
    if !tree.split(target, dir, 0.5, fresh) {
        return;
    }
    *next_id += 1;
    let rects = layout_of(tree, cols, rows, mux);
    resize_all(panes, &rects); // старые панели поменяли размер — грид обязан следовать
    panes.push(new_pane(fresh, &rects, exec_cap, me, conf));
    *focus = panes.len() - 1;
}

/// Закрыть фокусную панель — вместе с процессом, который в ней жил (Веха 103).
///
/// До этого ребёнок оставался сиротой: панели нет, а процесс живёт и ждёт ввода, которого больше
/// никто не пришлёт. Теперь его завершает `SYS_KILL` — право на это у нас есть по родительству,
/// мы его и запускали.
fn close_pane(tree: &mut SplitTree, panes: &mut Vec<Pane>, focus: &mut usize) {
    if panes.is_empty() {
        return;
    }
    let id = panes[*focus].id;
    if panes.len() > 1 && !tree.close(id) {
        return;
    }
    if let Some(pid) = panes[*focus].child {
        sys::kill(pid);
    }
    panes.remove(*focus);
    if *focus >= panes.len() {
        *focus = panes.len().saturating_sub(1);
    }
}

/// Подогнать гриды под текущую раскладку.
fn resize_all(panes: &mut [Pane], rects: &[PaneRect]) {
    for p in panes.iter_mut() {
        let (w, h) = rect_size(rects, p.id);
        if p.grid.cols() != w || p.grid.rows() != h {
            // `Grid::resize` переносит содержимое; раньше здесь создавался НОВЫЙ грид, и при
            // каждом разбиении соседние панели чернели — самая заметная ошибка первой версии.
            p.grid.resize(w, h);
            // Веха 223.7 — сказать программе. До этого она узнавала размер ОДИН раз, на старте,
            // и растянутое окно заставало её врасплох: `ved` рисовал в старых границах.
            p.resized = true;
        }
    }
}

/// Положить клавишу в ящик фокусной панели. Ответ уйдёт в шаге 3 реактора — там же, где
/// обслуживаются запросы, пришедшие РАНЬШЕ клавиш.
// ── Веха 151: СОСТОЯНИЕ ТЕРМИНАЛА ─────────────────────────────────────────────────────────
//
// Сохраняем ИСТОРИЮ ВЫВОДА текстом — то, что человек видит, и то, что было над этим. Не образ
// памяти: шелл за терминалом это ОТДЕЛЬНЫЙ процесс, заморозить его вместе с нами нечем, и после
// возвращения он в любом случае новый. А вот вывод — наш, и он переживает ребут.
//
// Цвета при этом теряются, и это честная цена: восстановленное — уже не живые строки, а запись
// о них. Отделяем её чертой, чтобы это было видно, а не додумывалось.

/// Сколько строк истории сохраняем. Двести — это несколько экранов: дальше человек всё равно
/// ищет глазами, а не листает.

/// Потолок на объект состояния при чтении.
const HIST_MAX: usize = 64 * 1024;



/// Прочитать корень целиком (в пределах [`HIST_MAX`]).
fn read_root_text(cap: usize, name: &[u8]) -> Option<String> {
    let mut id = [0u8; 32];
    if sys::obj_get_root(cap, name, &mut id) != 32 {
        return None;
    }
    let mut buf = vec![0u8; HIST_MAX];
    let (got, full) = sys::obj_get_ex(cap, &id, &mut buf);
    if got == 0 || got > buf.len() {
        return None;
    }
    buf.truncate(got);
    let _ = full;
    String::from_utf8(buf).ok()
}

/// Веха 150 — ВСТАВИТЬ из буфера обмена в очередь ввода фокусной панели.
fn paste_clipboard(panes: &mut [Pane], focus: usize) -> usize {
    paste_named(panes, focus, sys::win::clip_read, sys::i18n::t("буфер обмена пуст"))
}

/// Веха 150.1 — вставить то, что в нас УРОНИЛИ. Читается ровно так же, как буфер обмена, и
/// разница только в том, кто назвал имя: буфер мы спросили сами, уроненное нам дали.
fn paste_dropped(panes: &mut [Pane], focus: usize) -> usize {
    paste_named(panes, focus, sys::win::drop_read, sys::i18n::t("уроненное уже забрали"))
}

/// Общая вставка: прочитать названный композитором объект и положить его как будто набранный.
///
/// Байты лежат в store, композитор назвал только их content-id: читаем своим правом на store.
/// Перевод строки НЕ пропускаем — вставить многострочный текст в шелл значит выполнить всё, кроме
/// последней строки, а этого никто не просил; заменяем пробелом, как делает большинство
/// терминалов и по той же причине.
fn paste_named(
    panes: &mut [Pane],
    focus: usize,
    read: fn(usize, &mut [u8]) -> Option<(u8, usize, usize)>,
    empty: &str,
) -> usize {
    // Право на store берём тем же способом, что и конфиг: по имени, а не вышло — перебором
    // ([`store_cap`]). Иначе вставка работала бы у одних поколений и молча не работала у других.
    let Some(cap) = store_cap() else {
        log_line("[term] вставка не вышла — права на store нет");
        return 0;
    };
    let mut buf = [0u8; PASTE_MAX];
    let Some((_, got, full)) = read(cap, &mut buf) else {
        log_line(&alloc::format!("[term] вставлять нечего ({})", empty));
        return 0;
    };
    for &b in &buf[..got] {
        push_input(panes, focus, if b == b'\n' || b == b'\r' { b' ' } else { b });
    }
    if full > got {
        log_line(&alloc::format!(
            "[term] вставлено {} из {} байт — буфер вставки {} байт",
            got, full, PASTE_MAX
        ));
    }
    got
}

fn push_input(panes: &mut [Pane], focus: usize, byte: u8) {
    if let Some(p) = panes.get_mut(focus) {
        // Набрал что-то — вернулись вниз. Так ведут себя все терминалы, и по делу: человек,
        // который начал печатать, хочет видеть, что печатает, а не то место, куда листал.
        p.scroll = 0;
        // Веха 223.7 — Ctrl+C (0x03) это НЕ байт для программы, а ПРОСЬБА ПРЕРВАТЬСЯ.
        //
        // Раньше он уезжал в ящик обычным байтом, и всё, чего добивался человек, — отмена
        // набранной строки в шелле: программа, которая не читает ввод (сборка, долгий счёт),
        // его не видела вовсе. Теперь он идёт ДВУМЯ путями сразу, и это не дублирование, а два
        // разных адресата: ждущий ввода узнает из ответа на чтение ([`stdio::IN_INTERRUPTED`]),
        // считающий в цикле — из флажка ядра (`SYS_INTERRUPTED`).
        //
        // Второе нажатие подряд кладёт насмерть. Довод простой: человек попросил дважды, а
        // программа, не спросившая флажок ни разу, не спросит его и на третий.
        if byte == 0x03 {
            p.intr = true;
            p.intr_count = p.intr_count.saturating_add(1);
            if let Some(child) = p.child {
                let hard = p.intr_count >= 2;
                let _ = sys::interrupt(child, hard);
            }
            return;
        }
        p.inbox.push(byte);
    }
}

/// Раскладка дерева в знакоместах; снизу оставлена строка под статус-бар.
/// `mux` — нужен ли мультиплексор. В ОКНЕ его нет (Веха 122.1, предложение владельца): колонками
/// и окнами занимается композитор, а панели внутри окна — это второй оконный менеджер внутри
/// первого. Тогда же освобождается нижняя строка: статус-бар панелей в окне не нужен, заголовок
/// рисует композитор.
///
/// Полноэкранный режим мультиплексор ОСТАВЛЯЕТ: там `term` и есть оконный менеджер — это
/// спасательный путь на машине без композитора.
fn layout_of(tree: &SplitTree, cols: usize, rows: usize, mux: bool) -> Vec<PaneRect> {
    let rows = if mux { rows.saturating_sub(1) } else { rows };
    tree.layout(
        Area { col: 0, row: 0, cols: cols as u16, rows: rows as u16 },
        if mux { 1 } else { 0 }, // зазор нужен только там, где панелей может быть несколько
    )
}

/// Размер панели в знакоместах (минимум 1×1 — вырожденную раскладку рендер переживать не обязан).
fn rect_size(rects: &[PaneRect], id: PaneId) -> (usize, usize) {
    rects
        .iter()
        .find(|r| r.id == id)
        .map(|r| (r.area.cols.max(1) as usize, r.area.rows.max(1) as usize))
        .unwrap_or((1, 1))
}

/// Где КУРСОР фокусной панели в координатах кадра. Считается тем же сложением, что и подсветка
/// каретки (`mark_caret`): две формулы «где курсор» разошлись бы на первом же разбиении.
fn caret_cell(panes: &[Pane], rects: &[PaneRect], focus: usize) -> (usize, usize) {
    let Some(p) = panes.get(focus) else { return (0, 0) };
    let Some(r) = rects.iter().find(|r| r.id == p.id) else { return (0, 0) };
    let c = p.grid.cursor();
    (r.area.col as usize + c.col, r.area.row as usize + c.row)
}

/// Веха 167.2 — какая ЯЧЕЙКА под точкой окна. Тем же делением, каким кадр и раскладывается.
fn cell_at(view: &View, x: usize, y: usize) -> (usize, usize) {
    let m = view.renderer.metrics();
    let (cw, ch) = (m.width.max(1) as usize, m.height.max(1) as usize);
    ((x / cw).min(view.cols.saturating_sub(1)), (y / ch).min(view.rows.saturating_sub(1)))
}

/// Отрезок строки `y`, попавший в выделение: `[от, до)` в столбцах. `None` — строка вне его.
///
/// Выделение ЛИНЕЙНОЕ, а не прямоугольное: человек выделяет ТЕКСТ, и на переносе строки он
/// ожидает продолжения, а не колонки. Прямоугольное пригодилось бы для таблиц — это отдельный
/// режим, и заводить его молча, вместо ожидаемого, нельзя.
fn sel_span(sel: Option<(usize, usize, usize, usize)>, y: usize, cols: usize) -> Option<(usize, usize)> {
    let (ac, ar, cc, cr) = sel?;
    let ((sc, sr), (ec, er)) =
        if (ar, ac) <= (cr, cc) { ((ac, ar), (cc, cr)) } else { ((cc, cr), (ac, ar)) };
    if y < sr || y > er {
        return None;
    }
    let from = if y == sr { sc } else { 0 };
    let to = if y == er { (ec + 1).min(cols) } else { cols };
    (to > from).then_some((from, to))
}

/// Текст выделенного — по тому же кадру, который нарисован.
fn sel_text(
    cells: &[Cell], cols: usize, sel: Option<(usize, usize, usize, usize)>,
) -> Option<String> {
    let (_, ar, _, cr) = sel?;
    let (sr, er) = (ar.min(cr), ar.max(cr));
    let mut out = String::new();
    for y in sr..=er {
        let (from, to) = match sel_span(sel, y, cols) {
            Some(v) => v,
            None => continue,
        };
        let mut line = String::new();
        for x in from..to {
            if let Some(c) = cells.get(y * cols + x) {
                line.push(if c.ch == '\0' { ' ' } else { c.ch });
            }
        }
        // Хвостовые пробелы — не текст, а пустое место сетки: в буфере они мусор.
        out.push_str(line.trim_end());
        if y < er {
            out.push('\n');
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Собрать кадр: панели по своим прямоугольникам + подсветка фокуса + статус-бар.
#[allow(clippy::too_many_arguments)]
fn compose(
    panes: &[Pane], rects: &[PaneRect], focus: usize, mode: Mode, cols: usize, rows: usize,
    conf: &Conf, mux: bool,
) -> Vec<Cell> {
    // Общий кадр — мозаика из гридов панелей: у каждой свой, склеиваем по ячейкам.
    let mut cells = vec![Cell::default(); cols * rows];
    for (i, p) in panes.iter().enumerate() {
        let Some(r) = rects.iter().find(|r| r.id == p.id) else {
            continue;
        };
        for row in 0..r.area.rows as usize {
            for col in 0..r.area.cols as usize {
                let (x, y) = (r.area.col as usize + col, r.area.row as usize + row);
                if x < cols && y < rows {
                    cells[y * cols + x] = p.grid.view_cell(col, row, p.scroll);
                }
            }
        }
        if i == focus {
            // Подсветка «какая панель активна» имеет смысл, только когда панелей несколько.
            if mux {
                mark_focus(&mut cells, r, cols, rows);
            }
            mark_caret(&mut cells, p, r, cols, rows);
        }
    }
    if mux {
        status_bar(&mut cells, panes, focus, mode, cols, rows, conf);
    }
    cells
}

/// Уехала ли ПОЛОСА строк вверх — и какая (Веха 120.3).
///
/// Возвращает `(dy, начало, сколько_строк)`: строки `начало+dy .. начало+dy+сколько` прошлого
/// кадра оказались на месте `начало .. начало+сколько` нынешнего.
///
/// Ищем полосу, а не весь кадр: у панели есть рамка, а внизу живёт статус-бар — они на месте,
/// и проверка «весь кадр уехал» не срабатывала НИКОГДА (первая же строка не совпадала).
/// Это и был урок замера: экономия, которая не включается, — не экономия.
///
/// Требуем полосу хотя бы в восемь строк: на коротких совпадение — это случайно совпавшая
/// пустота, и пересылка сдвига обошлась бы дороже самих строк.
///
/// ## Веха 169 — и полоса обязана быть НЕ ПУСТОЙ
///
/// Восьми строк мало: пустых строк на экране терминала обычно три десятка, и пустая полоса
/// совпадает со сдвинутой копией себя при ЛЮБОМ `dy`. То есть на каждом кадре, где ничего не
/// прокручивалось, отсюда возвращался призрачный сдвиг пустоты.
///
/// Сам по себе он был безвреден — пересылка пустых строк поверх пустых ничего не меняет. Но
/// пиксели она двигает НЕ ПУСТЫЕ: поверх пустых строк лежит подсветка выделения, и её полоса
/// уезжала вверх на строку за кадр, никем не перерисованная. Это ровно то, что владелец видел:
/// «выделение постоянно куда-то уезжает».
///
/// Поэтому полоса засчитывается, только если в ней есть хоть одна строка со знаками. Пустота,
/// уехавшая вверх, — не прокрутка, а совпадение.
///
/// ## Веха 230.3 — и строки в полосе обязаны быть РАЗНЫМИ
///
/// Запрет пустоты закрыл половину дыры. Вторая открылась, как только в терминале появилась
/// полноэкранная программа ([[void-ui]], тулкит `tui/`): редактор рисует за концом файла
/// столбец одинаковых тильд, и ПОЛОСА ОДИНАКОВЫХ СТРОК совпадает со своей сдвинутой копией
/// точно так же, как пустая, — только она не пустая и прежнюю проверку проходит.
///
/// Выглядело это так: первый кадр редактора вставал на место, а со второго экран уезжал на
/// строку — строка состояния оставалась нарисованной дважды, в старом месте и в новом. Искали
/// в тулките (думали: пишем в правый нижний угол и прокручиваем терминал), а виновата была
/// оптимизация здесь.
///
/// Правило теперь общее и короткое: **сдвиг виден только там, где строки различимы**. Полоса из
/// одинаковых строк не доказывает ничего — ни пустая, ни полная.
fn band_is_uniform(now: &[Cell], cols: usize, start: usize, run: usize) -> bool {
    let first = &now[start * cols..(start + 1) * cols];
    !(start + 1..start + run).any(|y| now[y * cols..(y + 1) * cols] != *first)
}

/// Уехала ли полоса строк вверх (продолжение).
fn detect_scroll(prev: &[Cell], now: &[Cell], cols: usize, rows: usize) -> Option<(usize, usize, usize)> {
    const MIN_BAND: usize = 8;
    if prev.len() != now.len() || rows < MIN_BAND + 2 {
        return None;
    }
    let blank = Cell::default();
    let filled: Vec<bool> = (0..rows)
        .map(|y| now[y * cols..(y + 1) * cols].iter().any(|c| *c != blank))
        .collect();
    let same = |y: usize, dy: usize| {
        now[y * cols..(y + 1) * cols] == prev[(y + dy) * cols..(y + dy + 1) * cols]
    };
    let mut best: Option<(usize, usize, usize)> = None;
    for dy in 1..=(rows / 2) {
        let limit = rows - dy;
        let (mut start, mut run) = (0usize, 0usize);
        let (mut cur_start, mut cur) = (0usize, 0usize);
        for y in 0..limit {
            if same(y, dy) {
                if cur == 0 {
                    cur_start = y;
                }
                cur += 1;
                if cur > run {
                    run = cur;
                    start = cur_start;
                }
            } else {
                cur = 0;
            }
        }
        let real = filled[start..start + run].iter().any(|&f| f);
        let distinct = run > 0 && !band_is_uniform(now, cols, start, run);
        if run >= MIN_BAND && real && distinct && best.map_or(true, |(_, _, b)| run > b) {
            best = Some((dy, start, run));
        }
    }
    best
}

/// СПИСОК изменившихся строк. Списком, а не диапазоном: при выводе меняются одна-две строки, а
/// диапазон «от первой до последней» захватил бы всё между ними — например строку вывода и
/// статус-бар внизу, то есть весь экран.
fn dirty_rows(prev: &[Cell], now: &[Cell], cols: usize, rows: usize) -> Vec<usize> {
    if prev.len() != now.len() {
        return (0..rows).collect(); // первый кадр или сменилась геометрия — весь экран
    }
    (0..rows)
        .filter(|&y| {
            let r = y * cols..(y + 1) * cols;
            prev[r.clone()] != now[r]
        })
        .collect()
}

/// Пометить фокусную панель по краям зазора: сплошную рамку рисовать негде — зазор между
/// панелями ровно одно знакоместо, а внутри панели каждая ячейка занята содержимым.
///
/// Веха 101 — помечаются **все четыре стороны, где зазор есть**, а не только левая и верхняя.
/// Прежняя версия оставляла панель в левом верхнем углу вовсе без пометки: зазора там нет, и
/// «где фокус» приходилось узнавать из статус-бара. У любой панели при двух и более панелях
/// зазор есть хотя бы с одной стороны — значит пометка будет всегда.
/// Текстовый курсор панели — инверсией знакоместа (Веха 120.1).
///
/// Его не было НИКОГДА: пока в панелях жили только шеллы, каждый рисовал себе подчёркивание сам
/// (`vsh`, `vvsh`), и отсутствия общего курсора никто не замечал. Первая же полноэкранная
/// программа (`ved`) показала цену: место ввода видно не было вовсе.
///
/// Инверсия, а не подчёркивание: она видна на любом фоне и не зависит от шрифта — символ под
/// курсором остаётся читаемым. Рисуется ТОЛЬКО у панели в фокусе (курсор — это «куда попадёт
/// клавиша», и два курсора означали бы два места ввода) и только когда панель не пролистана
/// назад: в истории курсора нет, он в живом кадре.
fn mark_caret(cells: &mut [Cell], p: &Pane, r: &PaneRect, cols: usize, rows: usize) {
    if p.scroll > 0 {
        return;
    }
    let c = p.grid.cursor();
    if !c.visible {
        return; // программа спрятала курсор (`ESC[?25l`) — это её право
    }
    let (x, y) = (r.area.col as usize + c.col, r.area.row as usize + c.row);
    if c.col < r.area.cols as usize && c.row < r.area.rows as usize && x < cols && y < rows {
        cells[y * cols + x].flags |= ereb_core::CellFlags::REVERSE;
    }
}

/// Рамка вокруг активной панели.
///
/// Знаки — из псевдографики CP866 (`│`, `─`), а не изящные `▏`/`▔`: последних нет ни в CP866, ни
/// в запасном битмапном шрифте, и на машине без установленного TTF граница панелей выводилась
/// столбиком вопросительных знаков (нашлось при проверке спасательного пути, Веха 122.1).
fn mark_focus(cells: &mut [Cell], r: &PaneRect, cols: usize, rows: usize) {
    let mut mark = |x: usize, y: usize, ch: char| {
        if x < cols && y < rows {
            let c = &mut cells[y * cols + x];
            c.ch = ch;
            c.fg = Color::Named(NamedColor::BrightCyan);
        }
    };
    let (x0, y0) = (r.area.col as usize, r.area.row as usize);
    let x1 = x0 + r.area.cols.saturating_sub(1) as usize;
    let y1 = y0 + r.area.rows.saturating_sub(1) as usize;
    if x0 > 0 {
        for y in y0..=y1 {
            mark(x0 - 1, y, '│');
        }
    }
    if x1 + 1 < cols {
        for y in y0..=y1 {
            mark(x1 + 1, y, '│');
        }
    }
    if y0 > 0 {
        for x in x0..=x1 {
            mark(x, y0 - 1, '─');
        }
    }
    // Снизу — только если там ещё панельная область: последняя строка экрана занята статус-баром,
    // и писать в неё значит затирать его.
    if y1 + 1 < rows.saturating_sub(1) {
        for x in x0..=x1 {
            mark(x, y1 + 1, '─');
        }
    }
}

/// Статус-бар: сколько панелей, какая в фокусе, жив ли её процесс, подсказка по префиксу.
#[allow(clippy::too_many_arguments)]
fn status_bar(
    cells: &mut [Cell], panes: &[Pane], focus: usize, mode: Mode, cols: usize, rows: usize,
    conf: &Conf,
) {
    let y = rows - 1;
    // Цветом же: в режиме команд полоса другая, и это видно боковым зрением.
    let bg = if mode == Mode::Pane { NamedColor::BrightYellow } else { NamedColor::BrightCyan };
    let mut text = String::new();
    use core::fmt::Write;
    let _ = write!(text, " VOID · {} {}/{} ", sys::i18n::t("панель"), focus + 1, panes.len());
    if let Some(p) = panes.get(focus) {
        let _ = write!(
            text,
            "· {} ",
            if p.child.is_some() { sys::i18n::t("живая") } else { sys::i18n::t("мертва") }
        );
        // Прокрутка показывается ТОЛЬКО когда она есть: строка состояния, в которой всегда
        // написано «0 строк», перестаёт читаться. Зато когда вьюпорт поднят — это видно сразу,
        // и «почему не появляется новый вывод» перестаёт быть загадкой.
        if p.scroll > 0 {
            let _ = write!(text, "· ↑{} / {} ", p.scroll, p.grid.scrollback_len());
        }
    }
    // Режим показывается всегда: модальное управление без индикатора — способ потеряться.
    // Клавиши в подсказке берутся ИЗ СХЕМЫ: после Вехи 100 их задаёт конфиг, и подсказка,
    // повторяющая зашитые буквы, врала бы ровно тому, кто схему поменял.
    let _ = write!(text, "· {}", hint(conf, mode));
    let mut i = 0usize;
    for ch in text.chars() {
        if i >= cols {
            break;
        }
        let c = &mut cells[y * cols + i];
        c.ch = ch;
        c.fg = Color::Named(NamedColor::Black);
        c.bg = Color::Named(bg);
        i += 1;
    }
    while i < cols {
        let c = &mut cells[y * cols + i];
        c.ch = ' ';
        c.bg = Color::Named(bg);
        i += 1;
    }
}

/// Подсказка по текущему режиму — из действующей схемы, а не из литерала.
fn hint(conf: &Conf, mode: Mode) -> String {
    use core::fmt::Write;
    let mut s = String::new();
    if mode != Mode::Pane {
        return match conf.key_for(Mode::Normal, "mode-pane") {
            Some(k) => {
                let _ = write!(s, "{} — {}", k, sys::i18n::t("команды панелей"));
                s
            }
            None => s,
        };
    }
    // Без значка-«квадратика»: U+2B1B в шрифте нет, и вместо метки режима выходил тофу —
    // в статус-баре это читается как поломка. Режим и так виден цветом полосы и словом.
    let _ = write!(s, "{}", sys::i18n::t("ПАНЕЛИ:"));
    for (action, label) in
        [
            ("split-v", sys::i18n::t("разбить")),
            ("split-h", sys::i18n::t("поперёк")),
            ("close", sys::i18n::t("закрыть")),
            ("quit", sys::i18n::t("выход")),
        ]
    {
        if let Some(k) = conf.key_for(Mode::Pane, action) {
            let _ = write!(s, " {} {} ·", k, label);
        }
    }
    // Переходы — одной группой и не больше четырёх: в схеме по умолчанию их восемь (буквы и
    // стрелки), и полным списком подсказка вылезала за край полосы, обрываясь на полуслове.
    let nav: Vec<&str> = conf
        .binds
        .iter()
        .filter(|b| b.mode == Mode::Pane && b.action.starts_with("go-"))
        .map(|b| b.key.as_str())
        .collect();
    if !nav.is_empty() {
        let shown = nav.len().min(4);
        let _ = write!(
            s,
            " {}{} {}",
            nav[..shown].join(" "),
            if nav.len() > shown { " …" } else { "" },
            sys::i18n::t("переход")
        );
    }
    s
}

/// Право на экран: опознаём по тому, что его ПРИНЯЛ `SYS_VIDEO_INFO` (проба безобидна).
fn find_fb_cap() -> Option<usize> {
    // По имени (Веха 99.1), иначе перебором: проба безобидна — `SYS_VIDEO_INFO` ничего не меняет.
    sys::cap_named("FB")
        .filter(|&c| sys::video_info(c).is_some())
        .or_else(|| {
            (0..8)
                .map(sys::start_cap)
                .find(|&c| c != sys::NO_CAP && sys::video_info(c).is_some())
        })
}

// ── курсор мыши (Веха 115) ───────────────────────────────────────────────────
//
// Курсор рисуется ПОВЕРХ кадра, прямо во фреймбуфер, и в теневую поверхность не попадает.
// Иначе его пришлось бы «стирать» перерисовкой знакомест, то есть гнать через растеризатор
// текст, который не менялся. А так движение стоит ровно два маленьких прямоугольника: вернуть
// пиксели под старым положением и нарисовать новое. Это тот же damage-подход, которым Веха 99.2
// вылечила отрисовку строк, — и он же понадобится композитору (ADR 0016: анимируем
// трансформации, а не содержимое).

const CUR_W: usize = 12;
const CUR_H: usize = 19;
/// Классическая стрелка: `#` — контур (чёрный), `.` — тело (белое), пробел — прозрачно.
/// Контур обязателен: белая стрелка на белом фоне иначе исчезает.
const CURSOR: [&str; CUR_H] = [
    "#           ",
    "##          ",
    "#.#         ",
    "#..#        ",
    "#...#       ",
    "#....#      ",
    "#.....#     ",
    "#......#    ",
    "#.......#   ",
    "#........#  ",
    "#.....##### ",
    "#..#..#     ",
    "#.# #..#    ",
    "##  #..#    ",
    "#    #..#   ",
    "     #..#   ",
    "      #.#   ",
    "      ###   ",
    "            ",
];

/// Нарисовать курсор во фреймбуфере. `pressed` — кнопка нажата: тело инвертируется, и это
/// единственная обратная связь, которая у нас пока есть на клик.
fn draw_cursor(info: &sys::VideoInfo, cx: usize, cy: usize, pressed: bool) {
    let bytes_pp = info.bpp / 8;
    let (fill_r, fill_g, fill_b) = if pressed { (90, 140, 255) } else { (255, 255, 255) };
    for (row, line) in CURSOR.iter().enumerate() {
        let y = cy + row;
        if y >= info.height {
            break;
        }
        for (col, ch) in line.bytes().enumerate() {
            let x = cx + col;
            if x >= info.width || ch == b' ' {
                continue;
            }
            let (r, g, b) = if ch == b'#' { (0, 0, 0) } else { (fill_r, fill_g, fill_b) };
            let px = pack(info, r, g, b);
            let dst = FB_VA + y * info.pitch + x * bytes_pp;
            unsafe {
                match bytes_pp {
                    4 => core::ptr::write_volatile(dst as *mut u32, px),
                    2 => core::ptr::write_volatile(dst as *mut u16, px as u16),
                    _ => {
                        core::ptr::write_volatile(dst as *mut u8, px as u8);
                        core::ptr::write_volatile((dst + 1) as *mut u8, (px >> 8) as u8);
                        core::ptr::write_volatile((dst + 2) as *mut u8, (px >> 16) as u8);
                    }
                }
            }
        }
    }
    fence();
}

/// Вернуть на место пиксели кадра в прямоугольнике (стирание курсора).
fn restore_rect(surface: &Surface, info: &sys::VideoInfo, x0: usize, y0: usize, w: usize, h: usize) {
    // (курсор и его стирание — мелкие прямоугольники; барьер ставится в конце каждой функции)
    let src = surface.data();
    let sw = surface.width() as usize;
    let sh = surface.height() as usize;
    let bytes_pp = info.bpp / 8;
    for y in y0..(y0 + h).min(info.height).min(sh) {
        for x in x0..(x0 + w).min(info.width).min(sw) {
            let p = (y * sw + x) * 4;
            let px = pack(info, src[p], src[p + 1], src[p + 2]);
            let dst = FB_VA + y * info.pitch + x * bytes_pp;
            unsafe {
                match bytes_pp {
                    4 => core::ptr::write_volatile(dst as *mut u32, px),
                    2 => core::ptr::write_volatile(dst as *mut u16, px as u16),
                    _ => {
                        core::ptr::write_volatile(dst as *mut u8, px as u8);
                        core::ptr::write_volatile((dst + 1) as *mut u8, (px >> 8) as u8);
                        core::ptr::write_volatile((dst + 2) as *mut u8, (px >> 16) as u8);
                    }
                }
            }
        }
    }
    fence();
}

/// Замерить, с какой скоростью машина пишет в фреймбуфер (Веха 115, требование ADR 0016).
///
/// В QEMU это обычная память хоста, и число ничего не значит. На настоящей машине фреймбуфер —
/// НЕКЭШИРУЕМЫЙ MMIO через PCIe, и вот там оно решает, возможны ли плавные анимации вообще:
/// полный кадр 1280×800×4 = 4 МиБ, и при 200 МБ/с это 20 мс — то есть 50 кадров в секунду ТОЛЬКО
/// на заливку экрана. Отсюда правило «анимируем трансформации, а не содержимое», и отсюда же
/// понятно, нужен ли WC-маппинг (PAT/MTRR).
fn measure_fb(info: &sys::VideoInfo) -> (u64, u64) {
    const PASSES: usize = 3;
    let bytes_pp = info.bpp / 8;
    let bytes = (PASSES * info.width * info.height * bytes_pp) as u64;

    // Проход A — по 4 байта, как писали раньше.
    let t0 = sys::monotonic_ns();
    for _ in 0..PASSES {
        for y in 0..info.height {
            let mut dst = FB_VA + y * info.pitch;
            for _ in 0..info.width {
                unsafe { core::ptr::write_volatile(dst as *mut u32, 0) };
                dst += bytes_pp;
            }
        }
    }
    fence();
    let a = bytes * 1000 / sys::monotonic_ns().saturating_sub(t0).max(1);

    // Проход B — по 8 байт (два пикселя разом). При UC это почти не помогает: цена в
    // транзакции, а не в байтах. При WC — помогает вдвое, потому что вдвое меньше записей
    // копится в буфер. Разница между A и B и есть ответ на вопрос «во что мы упёрлись».
    let t0 = sys::monotonic_ns();
    if bytes_pp == 4 {
        for _ in 0..PASSES {
            for y in 0..info.height {
                let mut dst = FB_VA + y * info.pitch;
                let mut x = 0;
                while x + 1 < info.width {
                    unsafe { core::ptr::write_volatile(dst as *mut u64, 0) };
                    dst += 8;
                    x += 2;
                }
                while x < info.width {
                    unsafe { core::ptr::write_volatile(dst as *mut u32, 0) };
                    dst += 4;
                    x += 1;
                }
            }
        }
    }
    fence();
    let b = bytes * 1000 / sys::monotonic_ns().saturating_sub(t0).max(1);
    (a, b)
}

/// Барьер записи. При write-combining записи копятся в буфере процессора и уходят пачкой —
/// без него последняя пачка может задержаться, и замер (как и кадр) окажется «быстрее» правды.
/// Инструкция непривилегированная, программе доступна.
///
/// На riscv барьера нет и не нужно: фреймбуфера там нет вовсе, а `term` собирается под обе
/// архитектуры лишь потому, что программы собираются все сразу (в store он сеется только на x86).
#[cfg(target_arch = "x86_64")]
fn fence() {
    unsafe { core::arch::asm!("sfence", options(nostack, preserves_flags)) };
}
#[cfg(not(target_arch = "x86_64"))]
fn fence() {}

/// Перенести кадр из RAM в фреймбуфер, упаковав пиксели в формат прошивки.
fn blit_rows(surface: &Surface, info: &sys::VideoInfo, base: usize, y_from: usize, y_to: usize) {
    let src = surface.data();
    let sw = surface.width() as usize;
    let bytes_pp = info.bpp / 8;
    let w = sw.min(info.width);
    let h = (surface.height() as usize).min(info.height).min(y_to);
    for y in y_from..h {
        let mut dst = base + y * info.pitch;
        let row = y * sw * 4;
        // Веха 117 — при write-combining выгодно писать ШИРЕ: пачку в 64 байта набирают 8
        // восьмибайтных записей вместо 16 четырёхбайтных. Пара соседних пикселей 32-бит
        // упаковывается в одно слово; хвост и невыровненное начало дописываются по 4 байта.
        if bytes_pp == 4 {
            let mut x = 0usize;
            if dst % 8 != 0 && x < w {
                let p = row + x * 4;
                let px = pack(info, src[p], src[p + 1], src[p + 2]);
                unsafe { core::ptr::write_volatile(dst as *mut u32, px) };
                dst += 4;
                x += 1;
            }
            while x + 1 < w {
                let p = row + x * 4;
                let a = pack(info, src[p], src[p + 1], src[p + 2]) as u64;
                let q = p + 4;
                let b = pack(info, src[q], src[q + 1], src[q + 2]) as u64;
                unsafe { core::ptr::write_volatile(dst as *mut u64, a | (b << 32)) };
                dst += 8;
                x += 2;
            }
            while x < w {
                let p = row + x * 4;
                let px = pack(info, src[p], src[p + 1], src[p + 2]);
                unsafe { core::ptr::write_volatile(dst as *mut u32, px) };
                dst += 4;
                x += 1;
            }
            continue;
        }
        for x in 0..w {
            let p = row + x * 4;
            let px = pack(info, src[p], src[p + 1], src[p + 2]);
            unsafe {
                match bytes_pp {
                    2 => core::ptr::write_volatile(dst as *mut u16, px as u16),
                    _ => {
                        core::ptr::write_volatile(dst as *mut u8, px as u8);
                        core::ptr::write_volatile((dst + 1) as *mut u8, (px >> 8) as u8);
                        core::ptr::write_volatile((dst + 2) as *mut u8, (px >> 16) as u8);
                    }
                }
            }
            dst += bytes_pp;
        }
    }
    // Пачки WC не должны залёживаться: кадр обязан оказаться на экране к моменту, когда мы
    // считаем его нарисованным.
    fence();
}

/// Упаковать RGB по раскладке прошивки (её сообщает `SYS_VIDEO_INFO`; зашивать нельзя — Веха 96).
#[inline]
fn pack(info: &sys::VideoInfo, r: u8, g: u8, b: u8) -> u32 {
    let mut out = 0u32;
    for (i, chan) in [r, g, b].iter().enumerate() {
        let (pos, size) = info.rgb[i];
        let size = size.clamp(1, 8);
        out |= ((*chan as u32) >> (8 - size)) << pos;
    }
    out
}
