//! Рисование прямо в буфер ratatui. Всё, что попадает на экран, очищается от
//! управляющих символов и обрезается по границам: текст от провайдера не может ни
//! выйти за область, ни управлять терминалом.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use raycat_config::Env;

use super::prefs::ColorMode;
use crate::term::{Tone, char_width, display_width, truncate};
use crate::util::sanitize;

pub(super) const GAP: usize = 2;
/// Зазор между соседними панелями: рамки не должны слипаться в одну линию.
pub(super) const PANEL_GAP: usize = 1;

// Палитра из 256 цветов: truecolor через ssh и `docker exec` не определить. Один акцент,
// три смысловых цвета одной светлоты и серые ступени. Цветных плашек с фоном нет: фон
// только у выделенной строки.

/// Акцент: название программы, активная вкладка, рамка панели в фокусе, кнопки.
const ACCENT: u8 = 111;
/// Фон выделенной строки.
const SELECTED: u8 = 236;
/// Рамки, разделители, пустая часть полоски.
const BORDER: u8 = 239;
/// Второстепенный текст и подписи. Светлее прежнего 245: на выделении 236
/// контраст должен быть не меньше 4.5.
const SECONDARY: u8 = 248;
const GREEN: u8 = 114;
const YELLOW: u8 = 222;
const RED: u8 = 210;
/// График скорости, как в btop: у черты темнее, к краю светлее. Приём в цвет акцента,
/// отдача приглушённым лавандовым.
const DOWN_INNER: u8 = 68;
const DOWN_OUTER: u8 = ACCENT;
const UP_INNER: u8 = 103;
const UP_OUTER: u8 = 146;
/// Клавиши в подсказках.
const BRIGHT: u8 = 255;

/// Заполненная и пустая части полоски.
pub(super) const GAUGE_FULL: char = '━';
pub(super) const GAUGE_EMPTY: char = '─';

/// Сколько из `cells` ячеек полоски заполнено при `percent` процентах.
pub(super) fn gauge_cells(percent: u128, cells: usize) -> usize {
    let total = u128::try_from(cells).unwrap_or(0);
    usize::try_from(percent.min(100) * total / 100).map_or(cells, |filled| filled.min(cells))
}

/// Сколько цветов реально доступно: после `NO_COLOR`/`TERM=dumb` и выбора в `tui.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Colors {
    None,
    Ansi16,
    Ansi256,
}

impl Colors {
    /// `allowed` — терминал вообще поддерживает цвет (`stdout` — tty). `NO_COLOR` и
    /// `TERM=dumb` проверяются здесь же, чтобы настройка не включала цвет вопреки им.
    pub(super) fn resolve(mode: ColorMode, allowed: bool, env: &Env) -> Self {
        if !allowed || opts_out(env) {
            return Self::None;
        }
        match mode {
            ColorMode::None => Self::None,
            ColorMode::Ansi16 => Self::Ansi16,
            ColorMode::Ansi256 => Self::Ansi256,
            ColorMode::Auto => Self::auto(env),
        }
    }

    /// На светлом фоне индексы 256-цветной палитры рассчитаны на тёмный фон, поэтому
    /// остаются ANSI-цвета: их значения задаёт сам терминал. `COLORFGBG` — единственный
    /// переносимый признак фона без запроса к терминалу.
    fn auto(env: &Env) -> Self {
        if light_background(env) {
            return Self::Ansi16;
        }
        let has = |key: &str, needle: &str| {
            env.get(key)
                .is_some_and(|value| value.to_lowercase().contains(needle))
        };
        if has("TERM", "256color")
            || has("TERM", "truecolor")
            || has("TERM", "direct")
            || has("COLORTERM", "truecolor")
            || has("COLORTERM", "24bit")
        {
            Self::Ansi256
        } else {
            Self::Ansi16
        }
    }
}

fn opts_out(env: &Env) -> bool {
    env.get("NO_COLOR").is_some_and(|value| !value.is_empty())
        || env.get("TERM").is_some_and(|term| term == "dumb")
}

/// Число после последней `;` в `COLORFGBG`; 7 и яркие цвета считаются светлым фоном.
pub(super) fn light_background(env: &Env) -> bool {
    let Some(value) = env.get("COLORFGBG") else {
        return false;
    };
    let Some(background) = value
        .rsplit(';')
        .next()
        .and_then(|part| part.parse::<u8>().ok())
    else {
        return false;
    };
    matches!(background, 7 | 9..=15)
}

/// Цвета по тонам. Без цвета остаются только жирный, тусклый, подчёркнутый и обратный.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Palette {
    colors: Colors,
    /// Светлый фон терминала: для ANSI-16 выбирается отдельная палитра.
    light: bool,
}

impl Palette {
    #[cfg(test)]
    pub(super) fn new(colors: Colors) -> Self {
        Self {
            colors,
            light: false,
        }
    }

    /// Палитра с учётом фона терминала. Светлый вариант нужен только ANSI-16.
    pub(super) fn with_light(colors: Colors, light: bool) -> Self {
        Self {
            colors,
            light: light && colors == Colors::Ansi16,
        }
    }

    /// Цвет индекса 256-цветной палитры или ANSI-имя; без цвета стиль не меняется.
    fn tint(self, style: Style, indexed: u8, ansi: Color) -> Style {
        match self.colors {
            Colors::None => style,
            Colors::Ansi16 => style.fg(ansi),
            Colors::Ansi256 => style.fg(Color::Indexed(indexed)),
        }
    }

    /// ANSI-16: на тёмном фоне яркие цвета xterm, на светлом — тёмные имена с DIM
    /// там, где терминал иначе рисовал бы светло-жёлтый или салатовый по белому.
    fn ansi_tone(self, tone: Tone, bold: bool) -> Style {
        let base = Style::new();
        let base = if bold {
            base.add_modifier(Modifier::BOLD)
        } else {
            base
        };
        if self.light {
            match tone {
                Tone::Plain => base,
                Tone::Bold => base.add_modifier(Modifier::BOLD),
                Tone::Dim => base.fg(Color::Black).add_modifier(Modifier::DIM),
                Tone::Header => base.fg(Color::Blue),
                Tone::Green => base.fg(Color::Green).add_modifier(Modifier::DIM),
                Tone::Yellow => base.fg(Color::Yellow).add_modifier(Modifier::DIM),
                Tone::Red => base.fg(Color::Red),
            }
        } else {
            match tone {
                Tone::Plain => base,
                Tone::Bold => base.add_modifier(Modifier::BOLD),
                Tone::Dim => base.fg(Color::Gray),
                Tone::Header => base.fg(Color::Cyan),
                Tone::Green => base.fg(Color::Green),
                Tone::Yellow => base.fg(Color::Yellow),
                Tone::Red => base.fg(Color::LightRed),
            }
        }
    }

    fn style(self, tone: Tone) -> Style {
        match self.colors {
            Colors::None => {
                let base = Style::new();
                match tone {
                    Tone::Plain | Tone::Green | Tone::Yellow => base,
                    Tone::Bold | Tone::Header | Tone::Red => base.add_modifier(Modifier::BOLD),
                    Tone::Dim => base.add_modifier(Modifier::DIM),
                }
            }
            Colors::Ansi16 => self.ansi_tone(tone, false),
            Colors::Ansi256 => {
                let base = Style::new();
                let bold = base.add_modifier(Modifier::BOLD);
                match tone {
                    Tone::Plain => base,
                    Tone::Bold => bold,
                    Tone::Dim => base.fg(Color::Indexed(SECONDARY)),
                    Tone::Header => self.tint(bold, ACCENT, Color::Cyan),
                    Tone::Green => self.tint(base, GREEN, Color::Green),
                    Tone::Yellow => self.tint(base, YELLOW, Color::Yellow),
                    Tone::Red => self.tint(bold, RED, Color::Red),
                }
            }
        }
    }

    fn border(self) -> Style {
        match self.colors {
            Colors::None => Style::new().add_modifier(Modifier::DIM),
            Colors::Ansi16 if self.light => {
                Style::new().fg(Color::Black).add_modifier(Modifier::DIM)
            }
            Colors::Ansi16 => Style::new().fg(Color::DarkGray),
            Colors::Ansi256 => Style::new().fg(Color::Indexed(BORDER)),
        }
    }

    fn active_border(self) -> Style {
        match self.colors {
            Colors::None => Style::new().add_modifier(Modifier::BOLD),
            Colors::Ansi16 if self.light => Style::new().fg(Color::Blue),
            Colors::Ansi16 => Style::new().fg(Color::Cyan),
            Colors::Ansi256 => Style::new().fg(Color::Indexed(ACCENT)),
        }
    }

    /// Состояние туннеля в шапке: цвет тона и жирный, без фона.
    fn state(self, tone: Tone) -> Style {
        match self.colors {
            Colors::None => Style::new().add_modifier(Modifier::BOLD),
            Colors::Ansi16 => self.ansi_tone(tone, true),
            Colors::Ansi256 => {
                let (indexed, ansi) = match tone {
                    Tone::Green => (GREEN, Color::Green),
                    Tone::Yellow => (YELLOW, Color::Yellow),
                    Tone::Red => (RED, Color::Red),
                    _ => (SECONDARY, Color::Gray),
                };
                self.tint(Style::new().add_modifier(Modifier::BOLD), indexed, ansi)
            }
        }
    }

    /// Активная вкладка: акцент, жирный и подчёркивание.
    fn active_tab(self) -> Style {
        let base = Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        match self.colors {
            Colors::None => base,
            Colors::Ansi16 if self.light => base.fg(Color::Blue),
            Colors::Ansi16 => base.fg(Color::Cyan),
            Colors::Ansi256 => self.tint(base, ACCENT, Color::Cyan),
        }
    }

    /// Строка графика скорости обычным начертанием: `down` — приём, иначе отдача;
    /// `outer` — строка у края графика, иначе у черты.
    fn graph(self, down: bool, outer: bool) -> Style {
        match self.colors {
            Colors::None => Style::new(),
            Colors::Ansi16 if self.light => {
                let color = match (down, outer) {
                    (true, false) => Color::Blue,
                    (true, true) => Color::Magenta,
                    (false, false) => Color::Red,
                    (false, true) => Color::Black,
                };
                Style::new().fg(color)
            }
            Colors::Ansi16 => {
                let (color, dim) = match (down, outer) {
                    (true, false) => (Color::Cyan, true),
                    (true, true) => (Color::LightCyan, false),
                    (false, false) => (Color::LightMagenta, true),
                    (false, true) => (Color::LightMagenta, false),
                };
                let style = Style::new().fg(color);
                if dim {
                    style.add_modifier(Modifier::DIM)
                } else {
                    style
                }
            }
            Colors::Ansi256 => {
                let (indexed, ansi) = match (down, outer) {
                    (true, false) => (DOWN_INNER, Color::Blue),
                    (true, true) => (DOWN_OUTER, Color::Cyan),
                    (false, false) => (UP_INNER, Color::Magenta),
                    (false, true) => (UP_OUTER, Color::LightMagenta),
                };
                self.tint(Style::new(), indexed, ansi)
            }
        }
    }

    /// Клавиша в подсказке: яркая и жирная. Подпись рядом — серая.
    fn key(self) -> Style {
        let base = Style::new().add_modifier(Modifier::BOLD);
        match self.colors {
            Colors::None => base,
            Colors::Ansi16 if self.light => base.fg(Color::Black),
            Colors::Ansi16 => base.fg(Color::White),
            Colors::Ansi256 => self.tint(base, BRIGHT, Color::White),
        }
    }

    /// Выделение: фон на всю строку. В ANSI-16 цвет текста не переживает смену темы
    /// надёжно, поэтому строка инвертируется: контраст даёт сам терминал.
    fn selected(self, style: Style) -> Style {
        match self.colors {
            Colors::None => style.add_modifier(Modifier::REVERSED | Modifier::BOLD),
            Colors::Ansi16 => Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD),
            Colors::Ansi256 => style
                .bg(Color::Indexed(SELECTED))
                .add_modifier(Modifier::BOLD),
        }
    }
}

/// Кусок строки одного тона.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Seg {
    pub(super) text: String,
    pub(super) tone: Tone,
    /// 0 — нужен всегда; чем больше число, тем раньше кусок пропадает на узком экране.
    pub(super) priority: u8,
}

impl Seg {
    pub(super) fn new(text: impl Into<String>, tone: Tone, priority: u8) -> Self {
        Self {
            text: text.into(),
            tone,
            priority,
        }
    }
}

/// Оставляет куски, которые помещаются в `width` с разделителем шириной `gap`:
/// обязательные (приоритет 0) всегда, остальные по возрастанию приоритета, пока есть
/// место. Порядок кусков сохраняется.
pub(super) fn fit(segs: Vec<Seg>, width: usize, gap: usize) -> Vec<Seg> {
    let mut order: Vec<(u8, usize)> = segs
        .iter()
        .enumerate()
        .map(|(index, seg)| (seg.priority, index))
        .collect();
    order.sort_unstable();
    let mut keep = vec![false; segs.len()];
    let mut used = 0;
    let mut count = 0;
    for (priority, index) in order {
        let Some(seg) = segs.get(index) else {
            continue;
        };
        let need = display_width(&seg.text) + if count > 0 { gap } else { 0 };
        if priority > 0 && used + need > width {
            break;
        }
        used += need;
        count += 1;
        if let Some(flag) = keep.get_mut(index) {
            *flag = true;
        }
    }
    segs.into_iter()
        .zip(keep)
        .filter_map(|(seg, kept)| kept.then_some(seg))
        .collect()
}

fn split_word(word: &str, width: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut piece = String::new();
    let mut used = 0;
    for c in word.chars() {
        let cell = char_width(c);
        if used + cell > width && !piece.is_empty() {
            pieces.push(std::mem::take(&mut piece));
            used = 0;
        }
        piece.push(c);
        used += cell;
    }
    if !piece.is_empty() {
        pieces.push(piece);
    }
    pieces
}

/// Переносит текст по словам на строки шириной не больше `width`; всё, что не
/// поместилось в `max_lines`, заменяется «…» в конце последней строки.
pub(super) fn wrap(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in sanitize(text).split_whitespace() {
        for piece in split_word(word, width) {
            let piece_width = display_width(&piece);
            if used > 0 && used + 1 + piece_width > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            if used > 0 {
                line.push(' ');
                used += 1;
            }
            line.push_str(&piece);
            used += piece_width;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            *last = truncate(&format!("{last}…"), width);
        }
    }
    lines
}

fn clean(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_control) {
        Cow::Owned(sanitize(text))
    } else {
        Cow::Borrowed(text)
    }
}

/// Область экрана с координатами от её левого верхнего угла.
pub(super) struct Canvas<'a> {
    buf: &'a mut Buffer,
    area: Rect,
    pub(super) width: usize,
    pub(super) height: usize,
    palette: Palette,
    dim: bool,
}

impl<'a> Canvas<'a> {
    pub(super) fn new(buf: &'a mut Buffer, palette: Palette) -> Self {
        let area = buf.area;
        Self {
            buf,
            area,
            width: usize::from(area.width),
            height: usize::from(area.height),
            palette,
            dim: false,
        }
    }

    /// Всё, что рисуется дальше, тускнеет: так выглядят устаревшие данные.
    pub(super) fn set_dim(&mut self, dim: bool) {
        self.dim = dim;
    }

    pub(super) fn style(&self, tone: Tone) -> Style {
        let style = self.palette.style(tone);
        if self.dim {
            style.add_modifier(Modifier::DIM)
        } else {
            style
        }
    }

    /// Рамка обычной панели.
    pub(super) fn chrome(&self) -> Style {
        let style = self.palette.border();
        if self.dim {
            style.add_modifier(Modifier::DIM)
        } else {
            style
        }
    }

    /// Рамка активной панели и окна.
    pub(super) fn active_frame(&self) -> Style {
        self.palette.active_border()
    }

    /// Название программы в шапке и кнопки окон: акцент, жирный.
    pub(super) fn accent(&self) -> Style {
        self.palette.style(Tone::Header)
    }

    /// Активная вкладка.
    pub(super) fn active_tab(&self) -> Style {
        self.palette.active_tab()
    }

    /// Строка графика скорости: `down` — приём, иначе отдача; `outer` — у края графика.
    pub(super) fn graph(&self, down: bool, outer: bool) -> Style {
        let style = self.palette.graph(down, outer);
        if self.dim {
            style.add_modifier(Modifier::DIM)
        } else {
            style
        }
    }

    /// Клавиша в подсказках нижней строки и в строке фильтров.
    pub(super) fn key_style(&self) -> Style {
        self.palette.key()
    }

    /// Состояние туннеля в шапке: цвет по тону.
    pub(super) fn state(&self, tone: Tone) -> Style {
        self.palette.state(tone)
    }

    /// Полоска на `cells` ячеек: заполненная часть цветом тона, пустая — цветом рамки.
    /// Без цвета заполненная часть жирная, пустая тусклая: их различает и толщина линии.
    pub(super) fn gauge(&mut self, x: usize, y: usize, percent: u128, cells: usize, tone: Tone) {
        let filled = gauge_cells(percent, cells);
        let full: String = std::iter::repeat_n(GAUGE_FULL, filled).collect();
        let empty: String = std::iter::repeat_n(GAUGE_EMPTY, cells - filled).collect();
        let style = self.style(tone).add_modifier(Modifier::BOLD);
        self.put_style(x, y, &full, filled, style);
        let rest = self.chrome();
        self.put_style(x + filled, y, &empty, cells - filled, rest);
    }

    /// Фон выделенной строки без цвета текста.
    pub(super) fn selected(&self) -> Style {
        self.palette.selected(Style::new())
    }

    /// Текст выделенной строки: цвет тона остаётся, фон и жирность добавляются.
    pub(super) fn selected_style(&self, tone: Tone) -> Style {
        self.palette.selected(self.style(tone))
    }

    /// Прямоугольник внутри текущей области; размер обрезается по ней.
    pub(super) fn sub(&mut self, x: usize, y: usize, width: usize, height: usize) -> Canvas<'_> {
        let x = x.min(self.width);
        let y = y.min(self.height);
        let width = width.min(self.width - x);
        let height = height.min(self.height - y);
        let area = Rect::new(
            self.area
                .x
                .saturating_add(u16::try_from(x).unwrap_or_default()),
            self.area
                .y
                .saturating_add(u16::try_from(y).unwrap_or_default()),
            u16::try_from(width).unwrap_or_default(),
            u16::try_from(height).unwrap_or_default(),
        );
        Canvas {
            buf: &mut *self.buf,
            area,
            width,
            height,
            palette: self.palette,
            dim: self.dim,
        }
    }

    /// Рамка прямоугольника `width × height` в точке `x, y` с заголовком в верхней линии.
    /// Возвращает область внутри рамки с отступом в одну ячейку с каждой стороны и
    /// в две ячейки по бокам.
    pub(super) fn boxed(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        title: Vec<Seg>,
        border: Style,
    ) -> Canvas<'_> {
        if height >= 2 && width >= 8 {
            let edge = "─".repeat(width - 2);
            let right = x + width - 1;
            if title.is_empty() {
                self.put_style(x, y, &format!("╭{edge}╮"), width, border);
            } else {
                self.put_style(x, y, "╭─", 2, border);
                let end = self.chain(y, x + 3, " · ", title, x + width - 4);
                self.put_style(end, y, " ", 1, border);
                let fill = (x + width - 2).saturating_sub(end);
                self.put_style(end + 1, y, &"─".repeat(fill), fill, border);
                self.put_style(right, y, "╮", 1, border);
            }
            for row in y + 1..y + height - 1 {
                self.put_style(x, row, "│", 1, border);
                self.put_style(right, row, "│", 1, border);
            }
            self.put_style(x, y + height - 1, &format!("╰{edge}╯"), width, border);
        }
        self.sub(
            x + 2,
            y + 1,
            width.saturating_sub(4),
            height.saturating_sub(2),
        )
    }

    /// Рамка на всю ширину строк `y..y + height` обычным цветом. Возвращает область внутри.
    pub(super) fn framed(&mut self, y: usize, height: usize, title: Vec<Seg>) -> Canvas<'_> {
        let width = self.width;
        let border = self.chrome();
        self.boxed(0, y, width, height, title, border)
    }

    /// Очищает прямоугольник: под окном не должно остаться следов экрана.
    pub(super) fn clear_rect(&mut self, x: usize, y: usize, width: usize, height: usize) {
        let blank = " ".repeat(width);
        for row in y..y + height {
            self.put_style(x, row, &blank, width, Style::reset());
        }
    }

    /// Приглушает всё вне прямоугольника: окно поверх экрана должно читаться первым.
    pub(super) fn scrim(&mut self, x: usize, y: usize, width: usize, height: usize) {
        let right = x.saturating_add(width);
        let bottom = y.saturating_add(height);
        for row in 0..self.height {
            for col in 0..self.width {
                if col >= x && col < right && row >= y && row < bottom {
                    continue;
                }
                let (Ok(dx), Ok(dy)) = (u16::try_from(col), u16::try_from(row)) else {
                    continue;
                };
                let at = (
                    self.area.x.saturating_add(dx),
                    self.area.y.saturating_add(dy),
                );
                if let Some(cell) = self.buf.cell_mut(at) {
                    cell.modifier.insert(Modifier::DIM);
                }
            }
        }
    }

    pub(super) fn put_style(&mut self, x: usize, y: usize, text: &str, max: usize, style: Style) {
        if y >= self.height || x >= self.width || max == 0 {
            return;
        }
        let room = max.min(self.width - x);
        let (Ok(dx), Ok(dy)) = (u16::try_from(x), u16::try_from(y)) else {
            return;
        };
        self.buf.set_stringn(
            self.area.x.saturating_add(dx),
            self.area.y.saturating_add(dy),
            clean(text),
            room,
            style,
        );
    }

    pub(super) fn put(&mut self, x: usize, y: usize, text: &str, max: usize, tone: Tone) {
        let style = self.style(tone);
        self.put_style(x, y, text, max, style);
    }

    /// Закрашивает всю строку `y` стилем, чтобы выделение шло от края до края.
    pub(super) fn fill(&mut self, y: usize, style: Style) {
        let blank = " ".repeat(self.width);
        self.put_style(0, y, &blank, self.width, style);
    }

    /// Строка из кусков с отступом; лишние куски убираются, последний обрезается.
    pub(super) fn line(&mut self, y: usize, indent: usize, segs: Vec<Seg>) {
        let gap = " ".repeat(GAP);
        self.chain(y, indent, &gap, segs, self.width);
    }

    /// Куски через `sep` (рисуется тусклым) от `indent` до `max` не включительно.
    /// Лишние куски убираются, последний обрезается. Возвращает x, где кончилась строка.
    pub(super) fn chain(
        &mut self,
        y: usize,
        indent: usize,
        sep: &str,
        segs: Vec<Seg>,
        max: usize,
    ) -> usize {
        let limit = max.min(self.width);
        let kept = fit(segs, limit.saturating_sub(indent), display_width(sep));
        let mut x = indent;
        for (index, seg) in kept.iter().enumerate() {
            if index > 0 {
                self.put(x, y, sep, limit.saturating_sub(x), Tone::Dim);
                x += display_width(sep);
            }
            let room = limit.saturating_sub(x);
            if room == 0 {
                break;
            }
            let text = truncate(&seg.text, room);
            self.put(x, y, &text, room, seg.tone);
            x += display_width(&text);
        }
        x.min(limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str, priority: u8) -> Seg {
        Seg::new(text, Tone::Plain, priority)
    }

    fn texts(segs: &[Seg]) -> Vec<&str> {
        segs.iter().map(|seg| seg.text.as_str()).collect()
    }

    fn row(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol().to_owned())
            .collect()
    }

    #[test]
    fn fit_drops_low_priority_pieces_first() {
        let segs = vec![
            seg("главное", 0),
            seg("второе", 2),
            seg("первое", 1),
            seg("третье", 3),
        ];
        let all = fit(segs.clone(), 100, GAP);
        assert_eq!(texts(&all), ["главное", "второе", "первое", "третье"]);
        let some = fit(segs.clone(), 7 + 2 + 6, GAP);
        assert_eq!(texts(&some), ["главное", "первое"]);
        let must = fit(segs, 3, GAP);
        assert_eq!(texts(&must), ["главное"]);
    }

    #[test]
    fn fit_stops_at_the_first_piece_that_does_not_fit() {
        let segs = vec![seg("а", 0), seg("длинный кусок", 1), seg("б", 2)];
        assert_eq!(texts(&fit(segs, 6, GAP)), ["а"]);
    }

    #[test]
    fn a_frame_puts_its_title_into_the_top_line() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 22, 3));
        {
            let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
            let title = vec![
                Seg::new("Узлы", Tone::Bold, 0),
                Seg::new("всего 3", Tone::Dim, 2),
            ];
            let mut inner = canvas.framed(0, 3, title);
            inner.line(0, 0, vec![seg("ab", 0)]);
        }
        assert_eq!(row(&buffer, 0), "╭─ Узлы · всего 3 ───╮");
        assert_eq!(row(&buffer, 1), format!("│ ab{}│", " ".repeat(17)));
        assert_eq!(row(&buffer, 2), format!("╰{}╯", "─".repeat(20)));
    }

    #[test]
    fn a_frame_without_a_title_is_a_plain_box() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
        {
            let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
            let _inner = canvas.framed(0, 3, Vec::new());
        }
        assert_eq!(row(&buffer, 0), "╭──────╮");
        assert_eq!(row(&buffer, 1), "│      │");
        assert_eq!(row(&buffer, 2), "╰──────╯");
    }

    #[test]
    fn a_box_away_from_the_left_edge_draws_inside_its_own_corners() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 3));
        {
            let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
            let border = canvas.chrome();
            let _inner = canvas.boxed(4, 0, 8, 3, Vec::new(), border);
        }
        assert_eq!(row(&buffer, 0), "    ╭──────╮");
        assert_eq!(row(&buffer, 2), "    ╰──────╯");
    }

    #[test]
    fn chain_joins_pieces_with_a_separator_and_reports_the_end() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
        let end = canvas.chain(0, 0, " · ", vec![seg("a", 0), seg("bc", 0)], 12);
        assert_eq!(end, 6);
        assert_eq!(row(&buffer, 0), "a · bc      ");
    }

    #[test]
    fn borders_are_grey_with_color_and_dim_without() {
        assert_eq!(
            Palette::new(Colors::Ansi256).border().fg,
            Some(Color::Indexed(239))
        );
        assert_eq!(Palette::new(Colors::None).border().fg, None);
        assert!(
            Palette::new(Colors::None)
                .border()
                .add_modifier
                .contains(Modifier::DIM)
        );
    }

    #[test]
    fn a_selected_row_is_painted_edge_to_edge() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
        let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::Ansi256));
        canvas.fill(0, canvas.selected());
        canvas.put_style(2, 0, "ab", 2, canvas.selected_style(Tone::Green));
        for x in 0..10 {
            assert_eq!(buffer[(x, 0)].bg, Color::Indexed(236), "ячейка {x}");
        }
        assert_eq!(buffer[(2, 0)].fg, Color::Indexed(114));
    }

    #[test]
    fn a_selected_row_without_color_is_reversed() {
        let plain = Palette::new(Colors::None);
        let selected = plain.selected(Style::new());
        assert!(selected.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(selected.bg, None);
    }

    #[test]
    fn wrap_breaks_on_words_and_cuts_long_words() {
        assert_eq!(
            wrap("раз два три четыре", 9, 5),
            ["раз два", "три", "четыре"]
        );
        assert_eq!(wrap("абвгдежзик", 4, 5), ["абвг", "дежз", "ик"]);
        assert_eq!(wrap("текст", 0, 5), Vec::<String>::new());
        assert_eq!(wrap("текст", 5, 0), Vec::<String>::new());
    }

    #[test]
    fn wrap_marks_the_cut_with_an_ellipsis() {
        let lines = wrap("раз два три четыре пять шесть", 8, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with('…'), "{lines:?}");
        assert!(lines.iter().all(|line| display_width(line) <= 8));
    }

    #[test]
    fn wrap_neutralizes_control_characters() {
        let lines = wrap("a\x1b[2Jb", 20, 3);
        assert!(lines.iter().all(|line| !line.contains('\x1b')));
    }

    #[test]
    fn drawing_is_clipped_to_the_buffer() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 2));
        let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
        canvas.put(4, 0, "абвгд", 10, Tone::Plain);
        canvas.put(0, 5, "ниже", 4, Tone::Plain);
        canvas.put(9, 0, "правее", 4, Tone::Plain);
        canvas.put(0, 1, "ноль", 0, Tone::Plain);
        assert_eq!(row(&buffer, 0), "    аб");
        assert_eq!(row(&buffer, 1), "      ");
    }

    #[test]
    fn control_characters_never_reach_the_buffer() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
        canvas.put(0, 0, "a\x1b[2Jb\x07", 12, Tone::Plain);
        let text = row(&buffer, 0);
        assert!(!text.contains('\x1b') && !text.contains('\x07'), "{text:?}");
        assert!(text.starts_with("a [2Jb"), "{text:?}");
    }

    #[test]
    fn a_line_cuts_the_last_piece_with_an_ellipsis() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
        canvas.line(0, 1, vec![seg("узел", 0), seg("очень длинный текст", 0)]);
        assert_eq!(row(&buffer, 0), " узел  очен…");
    }

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_color_depth_follows_the_file_and_the_terminal() {
        let auto = Colors::resolve(ColorMode::Auto, true, &env(&[("TERM", "xterm-256color")]));
        assert_eq!(auto, Colors::Ansi256);
        let plain = Colors::resolve(ColorMode::Auto, true, &env(&[("TERM", "xterm")]));
        assert_eq!(plain, Colors::Ansi16);
        let truecolor = Colors::resolve(
            ColorMode::Auto,
            true,
            &env(&[("TERM", "xterm"), ("COLORTERM", "truecolor")]),
        );
        assert_eq!(truecolor, Colors::Ansi256);
        let direct = Colors::resolve(ColorMode::Auto, true, &env(&[("TERM", "xterm-direct")]));
        assert_eq!(direct, Colors::Ansi256);
        // Светлый фон: индексы 256-цветной палитры на нём нечитаемы, остаются ANSI-цвета.
        let light = Colors::resolve(
            ColorMode::Auto,
            true,
            &env(&[("TERM", "xterm-256color"), ("COLORFGBG", "0;15")]),
        );
        assert_eq!(light, Colors::Ansi16);
        let dark = Colors::resolve(
            ColorMode::Auto,
            true,
            &env(&[("TERM", "xterm-256color"), ("COLORFGBG", "15;0")]),
        );
        assert_eq!(dark, Colors::Ansi256);
        assert_eq!(
            Colors::resolve(ColorMode::Ansi16, true, &env(&[])),
            Colors::Ansi16
        );
        assert_eq!(
            Colors::resolve(ColorMode::Ansi256, true, &env(&[])),
            Colors::Ansi256
        );
        assert_eq!(
            Colors::resolve(ColorMode::None, true, &env(&[])),
            Colors::None
        );
    }

    #[test]
    fn color_opt_outs_win_over_the_file() {
        for env in [env(&[("NO_COLOR", "1")]), env(&[("TERM", "dumb")])] {
            assert_eq!(
                Colors::resolve(ColorMode::Ansi256, true, &env),
                Colors::None
            );
        }
        assert_eq!(
            Colors::resolve(ColorMode::Ansi256, false, &env(&[])),
            Colors::None
        );
    }

    #[test]
    fn ansi16_uses_terminal_names_and_none_has_no_color() {
        let ansi = Palette::new(Colors::Ansi16);
        assert_eq!(ansi.style(Tone::Header).fg, Some(Color::Cyan));
        assert_eq!(ansi.style(Tone::Green).fg, Some(Color::Green));
        assert_eq!(ansi.style(Tone::Yellow).fg, Some(Color::Yellow));
        assert_eq!(ansi.style(Tone::Red).fg, Some(Color::LightRed));
        assert_eq!(ansi.border().fg, Some(Color::DarkGray));
        assert_eq!(ansi.active_tab().fg, Some(Color::Cyan));
        assert_eq!(ansi.state(Tone::Red).fg, Some(Color::LightRed));
        // В ANSI-16 выделение инвертируется: контраст даёт терминал, а не серый фон.
        let selected = ansi.selected(Style::new().fg(Color::Green));
        assert!(selected.add_modifier.contains(Modifier::REVERSED));
        assert!(selected.add_modifier.contains(Modifier::BOLD));
        assert_eq!(selected.fg, None);
        assert_eq!(selected.bg, None);
        let none = Palette::new(Colors::None);
        for tone in [
            Tone::Header,
            Tone::Green,
            Tone::Yellow,
            Tone::Red,
            Tone::Dim,
        ] {
            assert_eq!(none.style(tone).fg, None, "{tone:?}");
        }
        assert_eq!(none.border().fg, None);
        assert_eq!(none.selected(Style::new()).bg, None);
    }

    #[test]
    fn light_ansi16_palette_uses_dark_names_and_dim_for_bright_ones() {
        let light = Palette::with_light(Colors::Ansi16, true);
        assert_eq!(light.style(Tone::Header).fg, Some(Color::Blue));
        assert_eq!(light.style(Tone::Red).fg, Some(Color::Red));
        assert_eq!(light.style(Tone::Dim).fg, Some(Color::Black));
        assert_eq!(light.border().fg, Some(Color::Black));
        assert_eq!(light.active_tab().fg, Some(Color::Blue));
        assert_eq!(light.key().fg, Some(Color::Black));
        for tone in [Tone::Green, Tone::Yellow] {
            let style = light.style(tone);
            assert!(style.add_modifier.contains(Modifier::DIM), "{tone:?}");
            assert!(style.fg.is_some(), "{tone:?}");
        }
        let selected = light.selected(Style::new().fg(Color::Yellow));
        assert!(selected.add_modifier.contains(Modifier::REVERSED));
        assert_eq!(selected.fg, None);
        assert_eq!(selected.bg, None);
    }

    /// Цвет xterm по индексу 256-цветной палитры: куб 6×6×6 и серая лестница.
    fn xterm_rgb(index: u8) -> (f64, f64, f64) {
        const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
        if index < 16 {
            const ANSI: [(u8, u8, u8); 16] = [
                (0, 0, 0),
                (205, 0, 0),
                (0, 205, 0),
                (205, 205, 0),
                (0, 0, 238),
                (205, 0, 205),
                (0, 205, 205),
                (229, 229, 229),
                (127, 127, 127),
                (255, 0, 0),
                (0, 255, 0),
                (255, 255, 0),
                (92, 92, 255),
                (255, 0, 255),
                (0, 255, 255),
                (255, 255, 255),
            ];
            let (r, g, b) = ANSI.get(usize::from(index)).copied().unwrap_or((0, 0, 0));
            return (f64::from(r), f64::from(g), f64::from(b));
        }
        if index < 232 {
            let n = usize::from(index - 16);
            let component = |value: usize| f64::from(STEPS[value]);
            return (component(n / 36), component((n % 36) / 6), component(n % 6));
        }
        let level = 8 + 10 * (index - 232);
        let level = f64::from(level);
        (level, level, level)
    }

    fn relative_luminance((red, green, blue): (f64, f64, f64)) -> f64 {
        let channel = |value: f64| {
            let value = value / 255.0;
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)
    }

    fn contrast(first: u8, second: u8) -> f64 {
        let (bright, dark) = {
            let first = relative_luminance(xterm_rgb(first));
            let second = relative_luminance(xterm_rgb(second));
            if first > second {
                (first, second)
            } else {
                (second, first)
            }
        };
        (bright + 0.05) / (dark + 0.05)
    }

    #[test]
    fn semantic_colors_stay_readable_on_the_selected_row() {
        for color in [GREEN, YELLOW, RED] {
            let ratio = contrast(color, SELECTED);
            assert!(ratio >= 4.5, "контраст {color} на {SELECTED}: {ratio:.2}");
        }
        assert!(
            contrast(SECONDARY, SELECTED) >= 4.5,
            "второстепенный текст на выделении: {:.2}",
            contrast(SECONDARY, SELECTED)
        );
        assert!(
            contrast(SECONDARY, 0) >= 4.5,
            "второстепенный текст на тёмном фоне"
        );
    }

    fn ansi_index(color: Color) -> Option<u8> {
        match color {
            Color::Black => Some(0),
            Color::Red => Some(1),
            Color::Green => Some(2),
            Color::Yellow => Some(3),
            Color::Blue => Some(4),
            Color::Magenta => Some(5),
            Color::Cyan => Some(6),
            Color::Gray => Some(7),
            Color::DarkGray => Some(8),
            Color::LightRed => Some(9),
            Color::LightGreen => Some(10),
            Color::LightYellow => Some(11),
            Color::LightBlue => Some(12),
            Color::LightMagenta => Some(13),
            Color::LightCyan => Some(14),
            Color::White => Some(15),
            _ => None,
        }
    }

    fn ansi_contrast(foreground: Color, background: u8) -> f64 {
        let Some(index) = ansi_index(foreground) else {
            panic!("не ANSI-16 цвет: {foreground:?}");
        };
        let fg = xterm_rgb(index);
        let bg = xterm_rgb(background);
        let luminance = |rgb: (f64, f64, f64)| relative_luminance(rgb);
        let (a, b) = (luminance(fg), luminance(bg));
        let (bright, dark) = if a > b { (a, b) } else { (b, a) };
        (bright + 0.05) / (dark + 0.05)
    }

    #[test]
    fn every_ansi16_pair_and_the_light_variant_stay_readable() {
        // Тёмный фон: все явные цвета палитры дают не меньше 4.5.
        let dark = Palette::new(Colors::Ansi16);
        let tones = [
            Tone::Header,
            Tone::Green,
            Tone::Yellow,
            Tone::Red,
            Tone::Dim,
        ];
        for tone in tones {
            let style = dark.style(tone);
            let fg = style.fg.unwrap_or_else(|| panic!("нет цвета у {tone:?}"));
            let ratio = ansi_contrast(fg, 0);
            assert!(ratio >= 4.5, "тёмный {tone:?}: {fg:?} {ratio:.2}");
        }
        for style in [
            dark.border(),
            dark.active_tab(),
            dark.key(),
            dark.state(Tone::Red),
            dark.state(Tone::Green),
            dark.graph(true, false),
            dark.graph(true, true),
            dark.graph(false, false),
            dark.graph(false, true),
        ] {
            let fg = style.fg.unwrap_or(Color::Black);
            let ratio = ansi_contrast(fg, 0);
            assert!(ratio >= 4.5, "тёмный {style:?}: {ratio:.2}");
        }
        // Светлый фон: второстепенный текст и все явные цвета читаются на белом.
        let light = Palette::with_light(Colors::Ansi16, true);
        for (name, style) in [
            ("dim", light.style(Tone::Dim)),
            ("header", light.style(Tone::Header)),
            ("red", light.style(Tone::Red)),
            ("border", light.border()),
            ("active", light.active_tab()),
            ("key", light.key()),
            ("graph-down-in", light.graph(true, false)),
            ("graph-down-out", light.graph(true, true)),
            ("graph-up-in", light.graph(false, false)),
            ("graph-up-out", light.graph(false, true)),
        ] {
            let fg = style.fg.unwrap_or_else(|| panic!("{name}: нет цвета"));
            let ratio = ansi_contrast(fg, 15);
            assert!(ratio >= 4.5, "светлый {name}: {fg:?} {ratio:.2}");
        }
        assert!(
            ansi_contrast(Color::Black, 15) >= 4.5,
            "второстепенный на светлом фоне"
        );
        // Выделение в ANSI-16 инвертирует стандартную пару терминала (чёрный/белый).
        let default_pair = ansi_contrast(Color::Black, 15);
        assert!(default_pair >= 4.5, "выделение: {default_pair:.2}");
        for palette in [dark, light] {
            let selected = palette.selected(Style::new().fg(Color::Green));
            assert!(selected.add_modifier.contains(Modifier::REVERSED));
            assert!(selected.fg.is_none() && selected.bg.is_none());
        }
    }

    #[test]
    fn without_color_only_weight_remains() {
        let plain = Palette::new(Colors::None);
        assert_eq!(plain.style(Tone::Green), Style::new());
        assert_eq!(plain.style(Tone::Yellow), Style::new());
        assert_eq!(plain.style(Tone::Red).fg, None);
        assert!(plain.style(Tone::Red).add_modifier.contains(Modifier::BOLD));
        let colored = Palette::new(Colors::Ansi256);
        assert_eq!(colored.style(Tone::Green).fg, Some(Color::Indexed(114)));
        assert_eq!(colored.style(Tone::Red).fg, Some(Color::Indexed(210)));
    }

    #[test]
    fn stale_data_is_dimmed() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::Ansi256));
        canvas.set_dim(true);
        assert!(
            canvas
                .style(Tone::Green)
                .add_modifier
                .contains(Modifier::DIM)
        );
        canvas.set_dim(false);
        assert!(
            !canvas
                .style(Tone::Green)
                .add_modifier
                .contains(Modifier::DIM)
        );
    }

    #[test]
    fn a_gauge_fills_its_share_in_the_tone_and_leaves_the_rest_in_the_border_color() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
        {
            let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::Ansi256));
            canvas.gauge(0, 0, 34, 10, Tone::Green);
        }
        assert_eq!(row(&buffer, 0), "━━━───────");
        assert_eq!(buffer[(0, 0)].fg, Color::Indexed(114));
        assert_eq!(buffer[(3, 0)].fg, Color::Indexed(239));
        assert_eq!(gauge_cells(0, 10), 0);
        assert_eq!(gauge_cells(100, 10), 10);
        assert_eq!(gauge_cells(250, 10), 10);
    }

    #[test]
    fn the_speed_graph_is_darker_at_the_middle_and_never_bold() {
        let colored = Palette::new(Colors::Ansi256);
        let fg = |down, outer| colored.graph(down, outer).fg;
        assert_eq!(fg(true, false), Some(Color::Indexed(68)));
        assert_eq!(fg(true, true), Some(Color::Indexed(111)));
        assert_eq!(fg(false, false), Some(Color::Indexed(103)));
        assert_eq!(fg(false, true), Some(Color::Indexed(146)));
        for (down, outer) in [(true, true), (true, false), (false, true), (false, false)] {
            let style = colored.graph(down, outer);
            assert!(!style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(Palette::new(Colors::None).graph(down, outer), Style::new());
        }
    }

    #[test]
    fn a_scrim_dims_only_the_cells_outside_the_window() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 3));
        {
            let mut canvas = Canvas::new(&mut buffer, Palette::new(Colors::None));
            canvas.put(0, 0, "aa", 2, Tone::Plain);
            canvas.scrim(2, 1, 2, 1);
        }
        assert!(buffer[(0, 0)].modifier.contains(Modifier::DIM));
        assert!(!buffer[(2, 1)].modifier.contains(Modifier::DIM));
        assert!(!buffer[(3, 1)].modifier.contains(Modifier::DIM));
        assert!(buffer[(4, 1)].modifier.contains(Modifier::DIM));
        assert!(buffer[(1, 2)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn nothing_but_the_selected_row_has_a_background() {
        let colored = Palette::new(Colors::Ansi256);
        for tone in [Tone::Green, Tone::Yellow, Tone::Red, Tone::Dim] {
            assert_eq!(colored.state(tone).bg, None);
        }
        assert_eq!(colored.active_tab().bg, None);
        assert!(
            colored
                .active_tab()
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(colored.key().bg, None);
        assert_eq!(colored.state(Tone::Red).fg, Some(Color::Indexed(210)));
        let plain = Palette::new(Colors::None);
        assert_eq!(plain.state(Tone::Green).fg, None);
        assert_eq!(plain.active_tab().fg, None);
        assert_eq!(plain.key().fg, None);
    }
}
