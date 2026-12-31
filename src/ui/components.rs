use windows_reactor::*;

/// Shared semantic brush palette for WinUI 3 Fluent pages across dark and light modes.
#[derive(Clone, Copy)]
pub(super) struct UiColors {
    pub(super) accent: Brush,
    pub(super) accent_soft: Brush,
    pub(super) subtle_bg: Brush,
    pub(super) secondary: Brush,
    pub(super) tertiary: Brush,
    pub(super) divider: Brush,
    #[allow(dead_code)]
    pub(super) control_stroke: Brush,
    pub(super) danger: Brush,
    #[allow(dead_code)]
    pub(super) success: Brush,
    #[allow(dead_code)]
    pub(super) warning: Brush,
}

impl UiColors {
    pub(super) fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                accent: Brush::Solid(Color { a: 255, r: 0x4C, g: 0xC2, b: 0xFF }),
                accent_soft: Brush::Solid(Color { a: 42, r: 0x4C, g: 0xC2, b: 0xFF }),
                subtle_bg: Brush::Solid(Color { a: 20, r: 0xFF, g: 0xFF, b: 0xFF }),
                secondary: Brush::Solid(Color { a: 255, r: 0xC5, g: 0xC5, b: 0xC5 }),
                tertiary: Brush::Solid(Color { a: 255, r: 0x9A, g: 0x9A, b: 0x9A }),
                divider: Brush::Solid(Color { a: 255, r: 0x3A, g: 0x3A, b: 0x3A }),
                control_stroke: Brush::Solid(Color { a: 255, r: 0x9F, g: 0x9F, b: 0x9F }),
                danger: Brush::Solid(Color { a: 255, r: 0xFF, g: 0x99, b: 0xA4 }),
                success: Brush::Solid(Color { a: 255, r: 0x6C, g: 0xCB, b: 0x5F }),
                warning: Brush::Solid(Color { a: 255, r: 0xFC, g: 0xE1, b: 0x00 }),
            }
        } else {
            Self {
                accent: Brush::Solid(Color { a: 255, r: 0x00, g: 0x5F, b: 0xB8 }),
                accent_soft: Brush::Solid(Color { a: 26, r: 0x00, g: 0x5F, b: 0xB8 }),
                subtle_bg: Brush::Solid(Color { a: 12, r: 0x00, g: 0x00, b: 0x00 }),
                secondary: Brush::Solid(Color { a: 255, r: 0x5D, g: 0x5D, b: 0x5D }),
                tertiary: Brush::Solid(Color { a: 255, r: 0x76, g: 0x76, b: 0x76 }),
                divider: Brush::Solid(Color { a: 255, r: 0xE0, g: 0xE0, b: 0xE0 }),
                control_stroke: Brush::Solid(Color { a: 255, r: 0x87, g: 0x87, b: 0x87 }),
                danger: Brush::Solid(Color { a: 255, r: 0xC4, g: 0x2B, b: 0x1C }),
                success: Brush::Solid(Color { a: 255, r: 0x0F, g: 0x7B, b: 0x0F }),
                warning: Brush::Solid(Color { a: 255, r: 0x9D, g: 0x5D, b: 0x00 }),
            }
        }
    }
}

pub(super) fn section_title(title: &str) -> View {
    TextBlock::new()
        .text(title.to_string())
        .font_size(14.5)
        .font_weight(FontWeight::SEMI_BOLD)
        .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
        .into()
}

pub(super) fn grouped_card(children: Vec<View>) -> View {
    Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .content(StackPanel::new().children(children))
        .into()
}

pub(super) fn grouped_card_with_dividers(rows: Vec<View>, c: UiColors) -> View {
    let mut children = Vec::with_capacity(rows.len() * 2);
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(Border::new().height(1.0).background(c.divider).into());
        }
        children.push(row);
    }
    grouped_card(children)
}

#[allow(dead_code)]
pub(super) fn dimmed_card(rows: Vec<View>, enabled: bool, c: UiColors) -> View {
    let mut children = Vec::with_capacity(rows.len() * 2);
    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 {
            children.push(Border::new().height(1.0).background(c.divider).into());
        }
        children.push(row);
    }
    Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .opacity(if enabled { 1.0 } else { 0.45 })
        .content(StackPanel::new().children(children))
        .into()
}

pub(super) fn choice_row(
    title: &str,
    secondary: Option<&str>,
    selected: bool,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let radio: View = if selected {
        Border::new()
            .width(18.0)
            .height(18.0)
            .corner_radius(9.0)
            .border_brush(c.accent)
            .border_thickness(Thickness::uniform(5.0))
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .into()
    } else {
        Border::new()
            .width(18.0)
            .height(18.0)
            .corner_radius(9.0)
            .border_brush(c.control_stroke)
            .border_thickness(Thickness::uniform(1.5))
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .into()
    };

    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .into()
    };

    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .content(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(18.0, 13.0, 18.0, 13.0))
                .on_click(on_click)
                .content(
                    Grid::new()
                        .columns([GridLength::Auto, GridLength::Star(1.0)])
                        .column_spacing(14.0)
                        .children((radio, text_col)),
                ),
        )
        .into()
}

pub(super) fn toggle_row(
    glyph: Option<&str>,
    title: &str,
    secondary: Option<&str>,
    is_on: bool,
    enabled: bool,
    c: UiColors,
    on_toggled: Callback<bool>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new()
                    .text(title.to_string())
                    .font_size(14.0)
                    .text_wrapping(TextWrapping::Wrap),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .text_wrapping(TextWrapping::Wrap)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };

    let left_content: View = if let Some(g) = glyph {
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph(g)
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new().grid_column(1).content(text_col),
            ))
            .into()
    } else {
        Border::new().grid_column(0).content(text_col).into()
    };

    Border::new()
        .padding(Thickness::new(18.0, 12.0, 18.0, 12.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    left_content,
                    Border::new()
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(1)
                        .content(
                            ToggleSwitch::new()
                                .automation_name(title)
                                .is_on(is_on)
                                .is_enabled(enabled)
                                .on_content("")
                                .off_content("")
                                .min_width(0.0)
                                .on_toggled(on_toggled),
                        ),
                )),
        )
        .into()
}

pub(super) fn action_row(
    glyph: Option<&str>,
    title: &str,
    secondary: Option<&str>,
    value: Option<&str>,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };

    let left_content: View = if let Some(g) = glyph {
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph(g)
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new().grid_column(1).content(text_col),
            ))
            .into()
    } else {
        Border::new().grid_column(0).content(text_col).into()
    };

    let right_content: View = if let Some(v) = value {
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(10.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .children((
                TextBlock::new()
                    .text(v.to_string())
                    .font_size(13.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center),
                FontIcon::new()
                    .glyph("\u{E76C}")
                    .font_size(12.0)
                    .foreground(c.tertiary)
                    .vertical_alignment(VerticalAlignment::Center),
            ))
            .into()
    } else {
        FontIcon::new()
            .glyph("\u{E76C}")
            .font_size(12.0)
            .foreground(c.tertiary)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(1)
            .into()
    };

    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .content(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(18.0, 13.0, 18.0, 13.0))
                .on_click(on_click)
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(12.0)
                        .children((left_content, right_content)),
                ),
        )
        .into()
}

pub(super) fn info_row(
    glyph: Option<&str>,
    title: &str,
    secondary: Option<&str>,
    value: Option<&str>,
    c: UiColors,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new()
                    .text(title.to_string())
                    .font_size(14.0)
                    .text_wrapping(TextWrapping::Wrap),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .text_wrapping(TextWrapping::Wrap)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };

    let left_content: View = if let Some(g) = glyph {
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph(g)
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new().grid_column(1).content(text_col),
            ))
            .into()
    } else {
        Border::new().grid_column(0).content(text_col).into()
    };

    let inner: View = if let Some(v) = value {
        Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(12.0)
            .children((
                left_content,
                TextBlock::new()
                    .text(v.to_string())
                    .font_size(14.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1),
            ))
            .into()
    } else {
        left_content
    };

    Border::new()
        .padding(Thickness::new(18.0, 13.0, 18.0, 13.0))
        .content(inner)
        .into()
}

pub(super) const DYNAMIC_COMBO_MIN_WIDTH: f64 = 96.0;

pub(super) fn combo_row(
    title: &str,
    items: Vec<String>,
    selected: Option<usize>,
    on_changed: Callback<Option<usize>>,
) -> View {
    combo_row_width(title, items, selected, DYNAMIC_COMBO_MIN_WIDTH, on_changed)
}

pub(super) fn combo_row_width(
    title: &str,
    items: Vec<String>,
    selected: Option<usize>,
    min_width: f64,
    on_changed: Callback<Option<usize>>,
) -> View {
    let key = format!("{title}\u{1e}{}", items.join("\u{1f}"));
    Border::new()
        .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    TextBlock::new()
                        .text(title.to_string())
                        .font_size(14.0)
                        .text_wrapping(TextWrapping::Wrap)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    Grid::new()
                        .grid_column(1)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .vertical_alignment(VerticalAlignment::Center)
                        .keyed_children([keyed(
                            key,
                            ComboBox::new()
                                .min_width(min_width)
                                .horizontal_alignment(HorizontalAlignment::Right)
                                .vertical_alignment(VerticalAlignment::Center)
                                .items_source(items)
                                .selected_index(selected)
                                .on_selection_changed(on_changed),
                        )]),
                )),
        )
        .into()
}

pub(super) fn combo_row_enabled(
    title: &str,
    items: Vec<String>,
    selected: Option<usize>,
    min_width: f64,
    enabled: bool,
    key: String,
    on_changed: Callback<Option<usize>>,
) -> View {
    Border::new()
        .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    TextBlock::new()
                        .text(title.to_string())
                        .font_size(14.0)
                        .text_wrapping(TextWrapping::Wrap)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    Grid::new()
                        .grid_column(1)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .vertical_alignment(VerticalAlignment::Center)
                        .keyed_children([keyed(
                            key,
                            ComboBox::new()
                                .min_width(min_width)
                                .is_enabled(enabled)
                                .horizontal_alignment(HorizontalAlignment::Right)
                                .vertical_alignment(VerticalAlignment::Center)
                                .items_source(items)
                                .selected_index(selected)
                                .on_selection_changed(on_changed),
                        )]),
                )),
        )
        .into()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn combo_row_enabled_sub(
    title: &str,
    secondary: Option<&str>,
    items: Vec<String>,
    selected: Option<usize>,
    min_width: f64,
    enabled: bool,
    key: String,
    c: UiColors,
    on_changed: Callback<Option<usize>>,
) -> View {
    let left: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .children((
                TextBlock::new()
                    .text(title.to_string())
                    .font_size(14.0)
                    .text_wrapping(TextWrapping::Wrap),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .text_wrapping(TextWrapping::Wrap)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .into()
    };

    Border::new()
        .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    left,
                    Grid::new()
                        .grid_column(1)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .vertical_alignment(VerticalAlignment::Center)
                        .keyed_children([keyed(
                            key,
                            ComboBox::new()
                                .min_width(min_width)
                                .is_enabled(enabled)
                                .horizontal_alignment(HorizontalAlignment::Right)
                                .vertical_alignment(VerticalAlignment::Center)
                                .items_source(items)
                                .selected_index(selected)
                                .on_selection_changed(on_changed),
                        )]),
                )),
        )
        .into()
}

pub(super) struct QuickTileSpec {
    pub(super) glyph: &'static str,
    pub(super) label: String,
    pub(super) value: String,
    pub(super) is_toggle: bool,
    pub(super) on_click: Callback<()>,
}

fn quick_tile_card(
    glyph: &str,
    label: &str,
    value: &str,
    is_toggle: bool,
    c: UiColors,
    on_click: Callback<()>,
) -> Border {
    let sign = if is_toggle { "\u{E8AB}" } else { "\u{E76C}" };
    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .content(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
                .on_click(on_click)
                .content(
                    Grid::new()
                        .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(16.0)
                        .children((
                            FontIcon::new()
                                .glyph(glyph)
                                .font_size(20.0)
                                .foreground(c.accent)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                            StackPanel::new()
                                .spacing(2.0)
                                .grid_column(1)
                                .children((
                                    TextBlock::new()
                                        .text(label.to_string())
                                        .text_wrapping(TextWrapping::Wrap)
                                        .font_size(13.0)
                                        .foreground(c.secondary),
                                    TextBlock::new()
                                        .text(value.to_string())
                                        .text_wrapping(TextWrapping::Wrap)
                                        .font_size(15.0)
                                        .font_weight(FontWeight::SEMI_BOLD),
                                )),
                            FontIcon::new()
                                .glyph(sign)
                                .font_size(13.0)
                                .foreground(c.tertiary)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(2),
                        )),
                ),
        )
}

/// Renders a 2-column Fluent tile grid; if the count is odd, the last tile spans full width
/// flush with the grid edges instead of floating half-width in the middle.
pub(super) fn tile_grid_2col(mut tiles: Vec<QuickTileSpec>, c: UiColors) -> View {
    let trailing_odd = if tiles.len() % 2 == 1 {
        tiles.pop()
    } else {
        None
    };

    if tiles.is_empty() {
        return match trailing_odd {
            Some(t) => quick_tile_card(t.glyph, &t.label, &t.value, t.is_toggle, c, t.on_click).into(),
            None => StackPanel::new().into(),
        };
    }

    let num_rows = tiles.len() / 2;
    let row_defs = vec![GridLength::Auto; num_rows];
    let mut items: Vec<View> = Vec::with_capacity(tiles.len());
    for (idx, t) in tiles.into_iter().enumerate() {
        let col = (idx % 2) as i32;
        let row = (idx / 2) as i32;
        items.push(
            quick_tile_card(t.glyph, &t.label, &t.value, t.is_toggle, c, t.on_click)
                .grid_column(col)
                .grid_row(row)
                .into(),
        );
    }
    let pairs_grid = Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
        .column_spacing(10.0)
        .row_spacing(10.0)
        .rows(row_defs)
        .children(items);

    if let Some(t) = trailing_odd {
        let full_row = quick_tile_card(t.glyph, &t.label, &t.value, t.is_toggle, c, t.on_click);
        StackPanel::new()
            .spacing(10.0)
            .children((pairs_grid, full_row))
            .into()
    } else {
        pairs_grid.into()
    }
}

pub(super) fn hw_cell(
    glyph: &str,
    title: &str,
    value: &str,
    col: i32,
    row: i32,
    c: UiColors,
    on_click: Option<Callback<()>>,
) -> View {
    let icon = FontIcon::new()
        .glyph(glyph)
        .font_size(18.0)
        .foreground(c.secondary)
        .vertical_alignment(VerticalAlignment::Center)
        .grid_column(0);
    let body = StackPanel::new()
        .spacing(4.0)
        .grid_column(1)
        .children((
            TextBlock::new()
                .text(title.to_string())
                .text_wrapping(TextWrapping::Wrap)
                .font_size(13.0)
                .foreground(c.secondary),
            TextBlock::new()
                .text(value.to_string())
                .text_wrapping(TextWrapping::Wrap)
                .font_size(16.0)
                .font_weight(FontWeight::SEMI_BOLD),
        ));

    if let Some(cb) = on_click {
        Border::new()
            .pointer_cursor(InputSystemCursorShape::Hand)
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .grid_column(col)
            .grid_row(row)
            .content(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .horizontal_content_alignment(HorizontalAlignment::Stretch)
                    .padding(Thickness::new(20.0, 16.0, 16.0, 16.0))
                    .on_click(cb)
                    .content(
                        Grid::new()
                            .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                            .column_spacing(14.0)
                            .children((
                                icon,
                                body,
                                FontIcon::new()
                                    .glyph("\u{E76C}")
                                    .font_size(12.0)
                                    .foreground(c.tertiary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(2),
                            )),
                    ),
            )
            .into()
    } else {
        Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .padding(Thickness::new(20.0, 16.0, 16.0, 16.0))
            .grid_column(col)
            .grid_row(row)
            .content(
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Star(1.0)])
                    .column_spacing(14.0)
                    .children((icon, body)),
            )
            .into()
    }
}

#[allow(dead_code)]
pub(super) fn stepper_row(
    title: &str,
    secondary: Option<&str>,
    value: &str,
    can_dec: bool,
    can_inc: bool,
    c: UiColors,
    on_dec: Callback<()>,
    on_inc: Callback<()>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .into()
    };

    let controls = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(8.0)
        .vertical_alignment(VerticalAlignment::Center)
        .grid_column(1)
        .children((
            Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                Button::new()
                    .width(34.0)
                    .height(30.0)
                    .is_enabled(can_dec)
                    .content("−")
                    .on_click(on_dec),
            ),
            TextBlock::new()
                .text(value.to_string())
                .font_size(13.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .min_width(64.0)
                .text_alignment(TextAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
            Border::new().pointer_cursor(InputSystemCursorShape::Hand).content(
                Button::new()
                    .width(34.0)
                    .height(30.0)
                    .is_enabled(can_inc)
                    .content("+")
                    .on_click(on_inc),
            ),
        ));

    Grid::new()
        .margin(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(12.0)
        .children((text_col, controls))
        .into()
}

pub(super) fn button_row(
    title: &str,
    secondary: Option<&str>,
    btn_label: &str,
    enabled: bool,
    c: UiColors,
    on_click: Callback<()>,
) -> View {
    let text_col: View = if let Some(sub) = secondary {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .children((
                TextBlock::new().text(title.to_string()).font_size(14.0),
                TextBlock::new()
                    .text(sub.to_string())
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(0)
            .into()
    };

    let btn = Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .vertical_alignment(VerticalAlignment::Center)
        .grid_column(1)
        .content(
            Button::new()
                .min_width(96.0)
                .height(32.0)
                .is_enabled(enabled)
                .content(btn_label.to_string())
                .on_click(on_click),
        );

    Grid::new()
        .margin(Thickness::new(18.0, 11.0, 18.0, 11.0))
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(12.0)
        .children((text_col, btn))
        .into()
}

pub(super) fn hand_wrap(view: impl Into<View>) -> Border {
    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .content(view)
}

pub(super) fn keyed_action_btn(
    key: &'static str,
    label: &str,
    accent: bool,
    enabled: bool,
    min_w: f64,
    on_click: Callback<()>,
) -> KeyedView {
    keyed(key, hand_btn_wide(label, accent, enabled, min_w, on_click))
}

pub(super) fn compact_btn(label: &str, accent: bool, enabled: bool, on_click: Callback<()>) -> View {
    // Key by style so Accent -> Default never hits windows-reactor's `SetStyle(None)` which drops
    // WinUI 3's implicit rounded DefaultButtonStyle corners.
    let style_key = if accent { "b-acc" } else { "b-def" };
    let btn: View = Button::new()
        .style(if accent {
            ButtonStyle::Accent
        } else {
            ButtonStyle::Default
        })
        .min_width(0.0)
        .height(28.0)
        .padding(Thickness::xy(9.0, 0.0))
        .is_enabled(enabled)
        .content(
            TextBlock::new()
                .text(label.to_string())
                .font_size(12.0)
                .vertical_alignment(VerticalAlignment::Center),
        )
        .on_click(on_click)
        .into();
    hand_wrap(Grid::new().keyed_children([keyed(style_key, btn)])).into()
}

pub(super) fn hand_btn_tooltip(
    label: &str,
    tooltip: Option<&str>,
    accent: bool,
    enabled: bool,
    min_w: f64,
    on_click: Callback<()>,
) -> View {
    // Key by style so Accent -> Default never hits windows-reactor's `SetStyle(None)` which drops
    // WinUI 3's implicit rounded DefaultButtonStyle corners.
    let style_key = if accent { "b-acc" } else { "b-def" };
    let btn = Button::new()
        .style(if accent {
            ButtonStyle::Accent
        } else {
            ButtonStyle::Default
        })
        .min_width(min_w)
        .height(32.0)
        .is_enabled(enabled)
        .content(label.to_string())
        .on_click(on_click);
    let view: View = if let Some(tip) = tooltip {
        btn.tooltip(tip)
    } else {
        btn.into()
    };
    hand_wrap(Grid::new().keyed_children([keyed(style_key, view)])).into()
}

pub(super) fn hand_btn_wide(
    label: &str,
    accent: bool,
    enabled: bool,
    min_w: f64,
    on_click: Callback<()>,
) -> View {
    hand_btn_tooltip(label, None, accent, enabled, min_w, on_click)
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
