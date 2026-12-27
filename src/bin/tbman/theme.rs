// Thunderbolt/USB4 live device manager
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

use clap::ValueEnum;
use cursive::{
    With,
    theme::{
        BaseColor, BorderStyle, Color, ColorStyle, Effect, Palette, PaletteColor, PaletteStyle,
        Style, Theme,
    },
    utils::span::SpannedString,
};
use std::{env, sync::OnceLock};
use tbtools::Pdf;

// These are mostly the same as in the dark theme of the HTML page.
const PAGE: Color = Color::Rgb(0x07, 0x15, 0x25);
const SURFACE: Color = Color::Rgb(0x0d, 0x1f, 0x33);
const INK: Color = Color::Rgb(0xe6, 0xef, 0xf9);
const MUTED: Color = Color::Rgb(0x93, 0xab, 0xc5);
const DISABLED: Color = Color::Rgb(0x6b, 0x84, 0xa0);
const DIMMED: Color = Color::Rgb(0x46, 0x5c, 0x76);
const BORDER: Color = Color::Rgb(0x64, 0x8a, 0xb5);
const SELECTED: Color = Color::Rgb(0x1a, 0x4a, 0x7d);
const INACTIVE: Color = Color::Rgb(0x14, 0x2b, 0x45);
const ACCENT: Color = Color::Rgb(0x62, 0xb0, 0xf5);
const GREEN: Color = Color::Rgb(0x2f, 0xcc, 0xa8);
const YELLOW: Color = Color::Rgb(0xf0, 0xb4, 0x3c);
const RED: Color = Color::Rgb(0xf0, 0x7a, 0x7b);

/// Selects how everything looks like.
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Look {
    /// Dark colors, needs a terminal with 24-bit colors
    Dark,
    /// Works with any terminal
    Classic,
}

static LOOK: OnceLock<Look> = OnceLock::new();

// Terminals and consoles that are known to have only the basic colors.
fn is_basic_terminal(term: &str) -> bool {
    matches!(term, "" | "ansi" | "dumb" | "linux") || term.starts_with("vt")
}

/// Sets the look. If [`None`] uses what the terminal supports.
pub fn init(look: Option<Look>) {
    let _ = LOOK.set(look.unwrap_or_else(|| {
        // Do not use COLORTERM because it is not passed over ssh.
        if is_basic_terminal(&env::var("TERM").unwrap_or_default()) {
            Look::Classic
        } else {
            Look::Dark
        }
    }));
}

fn is_dark() -> bool {
    LOOK.get() == Some(&Look::Dark)
}

fn pick(dark: impl Into<Style>, classic: impl Into<Style>) -> Style {
    if is_dark() {
        dark.into()
    } else {
        classic.into()
    }
}

// Background comes from the view so that the selected row is highlighted as a whole.
fn text(color: Color) -> ColorStyle {
    ColorStyle::front(color)
}

fn bold(color: Color) -> Style {
    Style::from(text(color)).combine(Effect::Bold)
}

fn dark(background: Color) -> Theme {
    Theme {
        shadow: false,
        borders: BorderStyle::Simple,
        palette: Palette::default().with(|palette| {
            palette[PaletteColor::Background] = PAGE;
            palette[PaletteColor::View] = background;
            palette[PaletteColor::Primary] = INK;
            palette[PaletteColor::Secondary] = DIMMED;
            palette[PaletteColor::Tertiary] = MUTED;
            palette[PaletteColor::TitlePrimary] = ACCENT;
            palette[PaletteColor::TitleSecondary] = ACCENT;
            palette[PaletteColor::Highlight] = SELECTED;
            palette[PaletteColor::HighlightInactive] = INACTIVE;
            palette[PaletteColor::HighlightText] = INK;
            // Text uses the view style so this is only for the borders and unselected buttons.
            palette[PaletteStyle::Primary] = text(BORDER).into();
            // By default some of these are in reverse video which does not work with colored text.
            palette[PaletteStyle::Highlight] = ColorStyle::highlight().into();
            palette[PaletteStyle::EditableText] = ColorStyle::new(INK, SELECTED).into();
            palette[PaletteStyle::EditableTextCursor] = ColorStyle::new(PAGE, ACCENT).into();
            palette[PaletteStyle::EditableTextInactive] = ColorStyle::new(MUTED, INACTIVE).into();
            palette[PaletteStyle::HighlightInactive] = ColorStyle::highlight_inactive().into();
        }),
    }
}

/// Theme for what is outside of the other themes, like shadows of the dialogs.
pub fn screen() -> Theme {
    if is_dark() {
        dark(PAGE)
    } else {
        Theme::default()
    }
}

pub fn device_list() -> Theme {
    if is_dark() {
        return dark(PAGE);
    }

    Theme {
        shadow: false,
        borders: BorderStyle::Simple,
        palette: Palette::default().with(|palette| {
            palette[PaletteColor::Background] = BaseColor::Blue.dark();
            palette[PaletteColor::View] = BaseColor::Blue.dark();
            palette[PaletteColor::Primary] = BaseColor::White.dark();
            palette[PaletteColor::Secondary] = BaseColor::Black.dark();
            palette[PaletteColor::Tertiary] = BaseColor::Black.dark();
            palette[PaletteColor::TitlePrimary] = BaseColor::White.dark();
            palette[PaletteColor::TitleSecondary] = BaseColor::White.dark();
            palette[PaletteColor::Highlight] = BaseColor::Cyan.dark();
            palette[PaletteColor::HighlightInactive] = BaseColor::Cyan.dark();
            palette[PaletteColor::HighlightText] = BaseColor::Black.dark();
        }),
    }
}

pub fn footer() -> Theme {
    if is_dark() {
        return dark(PAGE);
    }

    Theme {
        shadow: false,
        borders: BorderStyle::Simple,
        palette: Palette::default().with(|palette| {
            palette[PaletteColor::Background] = BaseColor::Black.dark();
            palette[PaletteColor::View] = BaseColor::Black.dark();
            palette[PaletteColor::Primary] = BaseColor::White.dark();
            palette[PaletteColor::Secondary] = BaseColor::Black.dark();
            palette[PaletteColor::Tertiary] = BaseColor::Black.dark();
            palette[PaletteColor::TitlePrimary] = BaseColor::White.dark();
            palette[PaletteColor::TitleSecondary] = BaseColor::White.dark();
            palette[PaletteColor::Highlight] = BaseColor::Cyan.dark();
            palette[PaletteColor::HighlightInactive] = BaseColor::Blue.dark();
            palette[PaletteColor::HighlightText] = BaseColor::Black.dark();
        }),
    }
}

/// Theme for the line that tells this is not a live system.
pub fn saved() -> Theme {
    let (front, back) = if is_dark() {
        (PAGE, YELLOW)
    } else {
        (BaseColor::Black.dark(), BaseColor::Yellow.dark())
    };

    footer().with(|theme| {
        theme.palette[PaletteColor::View] = back;
        theme.palette[PaletteColor::Primary] = front;
        theme.palette[PaletteStyle::Primary] = ColorStyle::new(front, back).into();
    })
}

pub fn dialog() -> Theme {
    if is_dark() {
        return dark(SURFACE);
    }

    Theme {
        shadow: true,
        borders: BorderStyle::Simple,
        palette: Palette::default().with(|palette| {
            palette[PaletteColor::Background] = BaseColor::White.dark();
            palette[PaletteColor::View] = BaseColor::White.dark();
            palette[PaletteColor::Primary] = BaseColor::Black.dark();
            palette[PaletteColor::Secondary] = BaseColor::Black.light();
            palette[PaletteColor::Tertiary] = BaseColor::Black.dark();
            palette[PaletteColor::TitlePrimary] = BaseColor::Blue.dark();
            palette[PaletteColor::TitleSecondary] = BaseColor::Blue.dark();
            palette[PaletteColor::Highlight] = BaseColor::Cyan.dark();
            palette[PaletteColor::HighlightInactive] = BaseColor::Cyan.dark();
            palette[PaletteColor::HighlightText] = BaseColor::Black.dark();
        }),
    }
}

pub fn footer_key() -> Style {
    pick(
        bold(ACCENT),
        Style::from(ColorStyle::new(BaseColor::White, BaseColor::Black)),
    )
}

pub fn footer_desc() -> Style {
    pick(
        text(MUTED),
        Style::from(ColorStyle::new(BaseColor::Black, BaseColor::Cyan)),
    )
}

pub fn label() -> Style {
    pick(
        text(MUTED),
        Style::from(ColorStyle::new(BaseColor::White, BaseColor::Blue)).combine(Effect::Bold),
    )
}

pub fn authorized() -> Style {
    pick(
        bold(GREEN),
        Style::from(ColorStyle::new(BaseColor::Green, BaseColor::Blue)).combine(Effect::Bold),
    )
}

pub fn dialog_label() -> Style {
    pick(
        text(MUTED),
        Style::from(ColorStyle::new(BaseColor::Black, BaseColor::White)).combine(Effect::Bold),
    )
}

pub fn edit_active() -> (Style, Style) {
    if is_dark() {
        return (
            ColorStyle::new(INK, SELECTED).into(),
            ColorStyle::new(PAGE, ACCENT).into(),
        );
    }

    (
        Style::from(ColorStyle::new(BaseColor::Black, BaseColor::Cyan)),
        Style::from(ColorStyle::new(BaseColor::Cyan, BaseColor::Black)),
    )
}

pub fn edit_inactive() -> (Style, Style) {
    if is_dark() {
        let style = Style::from(ColorStyle::new(MUTED, INACTIVE));
        return (style, style);
    }

    (
        Style::from(ColorStyle::new(BaseColor::Black.light(), BaseColor::Cyan)),
        Style::from(ColorStyle::new(BaseColor::Black.light(), BaseColor::Cyan)),
    )
}

pub fn adapter_not_implemented() -> Style {
    pick(
        text(DISABLED),
        Style::from(ColorStyle::new(BaseColor::Black.light(), BaseColor::White)),
    )
}

/// State of an adapter.
#[derive(Clone, Copy)]
pub enum AdapterState {
    Active,
    LowPower,
    Training,
    Disabled,
    Inactive,
}

impl AdapterState {
    /// Returns `label` formatted according to the state.
    pub fn format(self, label: &str) -> SpannedString<Style> {
        if is_dark() {
            let color = match self {
                Self::Active | Self::LowPower => GREEN,
                Self::Training => YELLOW,
                Self::Disabled => DISABLED,
                Self::Inactive => RED,
            };
            return SpannedString::styled(format!("● {label:<16}"), text(color));
        }

        let style = match self {
            Self::Active => ColorStyle::new(BaseColor::White, BaseColor::Green),
            Self::LowPower => ColorStyle::new(BaseColor::Black, BaseColor::Green.light()),
            Self::Training => ColorStyle::new(BaseColor::Black, BaseColor::Yellow),
            Self::Disabled => ColorStyle::new(BaseColor::Black, BaseColor::Black.light()),
            Self::Inactive => ColorStyle::new(BaseColor::White, BaseColor::Red),
        };
        SpannedString::styled(format!("{label:^18}"), style)
    }
}

const CREDITS_WIDTH: u32 = 12;

fn credit_cells(kind: usize, cells: u32) -> SpannedString<Style> {
    let color = [ACCENT, DISABLED, SELECTED][kind];
    let classic = [
        BaseColor::Blue.dark(),
        BaseColor::Cyan.dark(),
        BaseColor::Black.light(),
    ][kind];

    if is_dark() {
        SpannedString::styled("━".repeat(cells as usize), text(color))
    } else {
        SpannedString::styled(
            " ".repeat(cells as usize),
            ColorStyle::new(BaseColor::White, classic),
        )
    }
}

/// Returns bar that shows how much of `total` credits are used and reserved.
pub fn credits(used: u32, reserved: u32, total: u32) -> SpannedString<Style> {
    // Always show them if there are any.
    let cells = |n: u32, room: u32| match n {
        0 => 0,
        _ => ((n * CREDITS_WIDTH + total / 2) / total.max(1)).clamp(1, room),
    };
    let used = cells(used, CREDITS_WIDTH - 1);
    let reserved = cells(reserved, CREDITS_WIDTH - used);

    let mut bar = credit_cells(0, used);
    bar.append(credit_cells(1, reserved));
    bar.append(credit_cells(2, CREDITS_WIDTH - used - reserved));
    bar
}

/// Returns description of the colors in [`credits()`].
pub fn credits_legend() -> SpannedString<Style> {
    let mut legend = SpannedString::styled("Credits: ", dialog_label());
    for (kind, name) in ["used", "reserved", "free"].iter().enumerate() {
        legend.append(credit_cells(kind, 2));
        legend.append(format!(" {name}  "));
    }
    legend
}

pub fn register_changed() -> Style {
    pick(
        bold(YELLOW),
        Style::from(ColorStyle::new(BaseColor::Red, BaseColor::White)),
    )
}

pub fn footer_indicator() -> Style {
    pick(
        bold(RED).combine(Effect::Blink),
        Style::from(ColorStyle::new(BaseColor::Red, BaseColor::Cyan)).combine(Effect::Blink),
    )
}

pub fn dialog_indicator() -> Style {
    pick(
        bold(RED).combine(Effect::Blink),
        Style::from(ColorStyle::new(BaseColor::Red, BaseColor::White)).combine(Effect::Blink),
    )
}

pub fn trace_dropped() -> Style {
    pick(
        bold(RED),
        Style::from(ColorStyle::new(BaseColor::Red, BaseColor::White)).combine(Effect::Bold),
    )
}

pub fn trace_timestamp() -> Style {
    pick(text(MUTED), Style::default())
}

pub fn trace_packet(pdf: Pdf) -> Style {
    let color = match pdf {
        Pdf::ReadRequest | Pdf::WriteRequest | Pdf::XdomainRequest | Pdf::IcmRequest => ACCENT,
        Pdf::ReadResponse | Pdf::WriteResponse | Pdf::XdomainResponse | Pdf::IcmResponse => GREEN,
        _ => YELLOW,
    };
    pick(text(color), Style::default())
}

pub fn trace_log() -> Style {
    pick(
        text(MUTED),
        Style::from(ColorStyle::new(BaseColor::Blue, BaseColor::White)),
    )
}

pub fn trace_log_error() -> Style {
    pick(
        text(RED),
        Style::from(ColorStyle::new(BaseColor::Red, BaseColor::White)),
    )
}

pub fn field_offset() -> Style {
    pick(
        text(MUTED),
        Style::from(ColorStyle::new(BaseColor::Magenta, BaseColor::White)).combine(Effect::Bold),
    )
}

pub fn field_value() -> Style {
    pick(
        bold(ACCENT),
        Style::from(ColorStyle::new(BaseColor::Cyan, BaseColor::White)).combine(Effect::Bold),
    )
}

pub fn field_shortname() -> Style {
    pick(
        text(YELLOW),
        Style::from(ColorStyle::new(BaseColor::Yellow, BaseColor::White)).combine(Effect::Bold),
    )
}

pub fn drom_crc_ok() -> Style {
    pick(
        bold(GREEN),
        Style::from(ColorStyle::new(BaseColor::Green, BaseColor::White)).combine(Effect::Bold),
    )
}

pub fn drom_crc_bad() -> Style {
    pick(
        bold(RED),
        Style::from(ColorStyle::new(BaseColor::Red, BaseColor::White)).combine(Effect::Bold),
    )
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn basic_terminals() {
        for term in ["", "ansi", "dumb", "linux", "vt100", "vt220"] {
            assert!(is_basic_terminal(term), "{term}");
        }
        for term in ["xterm-256color", "tmux-256color", "screen", "xterm-kitty"] {
            assert!(!is_basic_terminal(term), "{term}");
        }
    }
}
