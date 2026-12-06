//! 이미지 자르기 화면(ADR-0059): 이미지 삽입 대화상자 안에서 자를 영역을 정하고, 매직 크롭으로 삽화 자리를
//! 찾는다. 매직 크롭이 찾을 범위(인식 범위)도 드래그로 정한다. 정하지 않으면 이미지 전체에서 찾는다.
//!
//! 이미지는 EXIF 방향대로 돌려 풀고(`crate::image_crop::decode_oriented`), 영역은 그 픽셀 좌표로 둔다.
//! 실제로 자르는 일은 삽입할 때 대화상자가 한다(새 첨부파일로 쓴다).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::*;
use image::DynamicImage;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::style::*;
use crate::icons;
use crate::image_crop::{self, CropRect};

/// 자르기 화면의 이미지 칸 높이.
const EDITOR_HEIGHT: f32 = 320.0;

/// 화면에 그릴 미리보기의 긴 변(px). 대화상자 폭의 두 배(레티나)를 넘게 둔다.
const PREVIEW_SIDE: u32 = 1600;

/// 가장자리를 잡는 거리(화면 px).
const EDGE_HIT: f32 = 6.0;

/// 모서리 손잡이 크기(화면 px).
const HANDLE_SIZE: f32 = 8.0;

/// 영역의 가장 작은 변(화면 px).
const MIN_SIDE: f32 = 8.0;

/// 드래그로 정하는 것.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Crop,
    Range,
}

/// 이미지 안의 영역(픽셀, 소수). 드래그하는 동안 반올림 오차가 쌓이지 않게 소수로 둔다.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl Area {
    fn from_points(a: (f32, f32), b: (f32, f32)) -> Self {
        Self {
            left: a.0.min(b.0),
            top: a.1.min(b.1),
            right: a.0.max(b.0),
            bottom: a.1.max(b.1),
        }
    }

    fn from_crop(rect: CropRect) -> Self {
        Self {
            left: rect.x as f32,
            top: rect.y as f32,
            right: rect.right() as f32,
            bottom: rect.bottom() as f32,
        }
    }

    fn width(&self) -> f32 {
        self.right - self.left
    }

    fn height(&self) -> f32 {
        self.bottom - self.top
    }

    /// 픽셀 영역으로 반올림한다. 변은 적어도 1px.
    fn to_crop(self, size: (u32, u32)) -> CropRect {
        let x = (self.left.round().max(0.0) as u32).min(size.0.saturating_sub(1));
        let y = (self.top.round().max(0.0) as u32).min(size.1.saturating_sub(1));
        let right = (self.right.round() as u32).clamp(x + 1, size.0.max(x + 1));
        let bottom = (self.bottom.round() as u32).clamp(y + 1, size.1.max(y + 1));
        CropRect::new(x, y, right - x, bottom - y)
    }
}

/// 움직이는 변.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct Edges {
    left: bool,
    top: bool,
    right: bool,
    bottom: bool,
}

impl Edges {
    fn cursor(self) -> CursorStyle {
        match (self.left || self.right, self.top || self.bottom) {
            (true, true) if self.left == self.top => CursorStyle::ResizeUpLeftDownRight,
            (true, true) => CursorStyle::ResizeUpRightDownLeft,
            (true, false) => CursorStyle::ResizeLeftRight,
            _ => CursorStyle::ResizeUpDown,
        }
    }
}

/// 영역 위에서 누른 자리.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Resize(Edges),
    Move,
}

#[derive(Clone, Copy, Debug)]
enum DragKind {
    /// 새 영역을 그린다. 조금이라도 끌어야 영역이 생긴다.
    New {
        anchor: (f32, f32),
    },
    Move {
        grab: (f32, f32),
        start: Area,
    },
    Resize {
        edges: Edges,
        start: Area,
    },
}

#[derive(Clone, Copy, Debug)]
struct Drag {
    target: Target,
    kind: DragKind,
}

impl Drag {
    fn cursor(&self) -> CursorStyle {
        match self.kind {
            DragKind::New { .. } => CursorStyle::Crosshair,
            DragKind::Move { .. } => CursorStyle::ClosedHand,
            DragKind::Resize { edges, .. } => edges.cursor(),
        }
    }
}

/// 연 이미지.
struct Loaded {
    image: Arc<DynamicImage>,
    preview: Arc<RenderImage>,
}

impl Loaded {
    fn size(&self) -> (u32, u32) {
        (self.image.width(), self.image.height())
    }
}

enum Load {
    Loading,
    Ready(Loaded),
    Failed,
}

/// 자르기 화면이 대화상자에 알리는 일.
pub(super) enum CropEvent {
    /// 자를 영역이 바뀌었다(크기 칸을 맞춘다).
    Changed,
    /// 완료를 눌렀다.
    Done,
}

/// 이미지 하나의 자르기 상태와 화면.
pub(super) struct ImageCropper {
    path: PathBuf,
    load: Load,
    crop: Option<Area>,
    range: Option<Area>,
    target: Target,
    drag: Option<Drag>,
    /// 매직 크롭 계산 중.
    magic: Option<Task<()>>,
    /// 매직 크롭이 찾지 못했을 때의 안내.
    note: Option<SharedString>,
    _load: Task<()>,
}

impl EventEmitter<CropEvent> for ImageCropper {}

impl ImageCropper {
    pub(super) fn new(path: PathBuf, cx: &mut Context<Self>) -> Self {
        let source = path.clone();
        let task = cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { load(&source) })
                .await;
            this.update(cx, |this, cx| {
                this.load = match loaded {
                    Some(loaded) => Load::Ready(loaded),
                    None => Load::Failed,
                };
                cx.notify();
            })
            .ok();
        });
        // 대화상자를 닫으면 미리보기 텍스처를 놓아 준다.
        cx.on_release(|this, cx| {
            if let Load::Ready(loaded) = &this.load {
                cx.drop_image(loaded.preview.clone(), None);
            }
        })
        .detach();
        Self {
            path,
            load: Load::Loading,
            crop: None,
            range: None,
            target: Target::Crop,
            drag: None,
            magic: None,
            note: None,
            _load: task,
        }
    }

    /// 자를 이미지 파일.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// 정한 자를 영역(픽셀). 없거나 아직 열지 못했으면 `None`.
    pub(super) fn crop(&self) -> Option<CropRect> {
        let Load::Ready(loaded) = &self.load else {
            return None;
        };
        self.crop.map(|area| area.to_crop(loaded.size()))
    }

    /// 방향대로 돌려 푼 이미지(자를 때 쓴다).
    pub(super) fn image(&self) -> Option<Arc<DynamicImage>> {
        match &self.load {
            Load::Ready(loaded) => Some(loaded.image.clone()),
            _ => None,
        }
    }

    /// 자를 영역을 없앤다(원본 그대로 넣는다).
    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.crop = None;
        self.note = None;
        cx.emit(CropEvent::Changed);
        cx.notify();
    }

    fn set_target(&mut self, target: Target, cx: &mut Context<Self>) {
        self.target = target;
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.range = None;
        self.magic = None;
        self.clear(cx);
    }

    fn area(&self, target: Target) -> Option<Area> {
        match target {
            Target::Crop => self.crop,
            Target::Range => self.range,
        }
    }

    fn set_area(&mut self, target: Target, area: Option<Area>, cx: &mut Context<Self>) {
        match target {
            Target::Crop => {
                self.crop = area;
                cx.emit(CropEvent::Changed);
            }
            Target::Range => self.range = area,
        }
        self.note = None;
        cx.notify();
    }

    /// 인식 범위 안에서 삽화를 찾아 자를 영역으로 둔다.
    fn magic_crop(&mut self, cx: &mut Context<Self>) {
        let Load::Ready(loaded) = &self.load else {
            return;
        };
        let size = loaded.size();
        let image = loaded.image.clone();
        let range = self.range.map(|area| area.to_crop(size));
        self.note = None;
        self.magic = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { image_crop::magic_crop(&image, range) })
                .await;
            this.update(cx, |this, cx| {
                this.magic = None;
                match found {
                    Some(rect) => {
                        this.target = Target::Crop;
                        this.set_area(Target::Crop, Some(Area::from_crop(rect)), cx);
                    }
                    None => this.note = Some(t!("insert.image.magic_not_found").into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// 이미지 칸에서 눌렀다. `placed`는 이미지가 그려진 자리.
    fn press(&mut self, position: Point<Pixels>, placed: Bounds<Pixels>, cx: &mut Context<Self>) {
        let Load::Ready(loaded) = &self.load else {
            return;
        };
        if self.magic.is_some() {
            return;
        }
        let size = loaded.size();
        let point = to_image(position, placed, size);
        let target = self.target;
        let kind = match self
            .area(target)
            .and_then(|area| hit_test(to_screen(area, placed, size), position))
        {
            Some(Hit::Move) => {
                let start = self.area(target).unwrap();
                DragKind::Move {
                    grab: (point.0 - start.left, point.1 - start.top),
                    start,
                }
            }
            Some(Hit::Resize(edges)) => DragKind::Resize {
                edges,
                start: self.area(target).unwrap(),
            },
            None => DragKind::New { anchor: point },
        };
        self.drag = Some(Drag { target, kind });
        cx.notify();
    }

    /// 누른 채 움직였다.
    fn drag_to(&mut self, position: Point<Pixels>, placed: Bounds<Pixels>, cx: &mut Context<Self>) {
        let (Some(drag), Load::Ready(loaded)) = (self.drag, &self.load) else {
            return;
        };
        let size = loaded.size();
        let point = to_image(position, placed, size);
        // 화면에서 MIN_SIDE px만큼을 이미지 픽셀로.
        let min = MIN_SIDE * size.0 as f32 / f32::from(placed.size.width).max(1.0);
        let area = match drag.kind {
            DragKind::New { anchor } => {
                let area = Area::from_points(anchor, point);
                if area.width() < min && area.height() < min {
                    return;
                }
                area
            }
            DragKind::Move { grab, start } => moved(start, grab, point, size),
            DragKind::Resize { edges, start } => resized(start, edges, point, min),
        };
        self.set_area(drag.target, Some(area), cx);
    }

    fn release(&mut self, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    /// 대화상자의 이미지 칸에 그릴 잘린 미리보기. 자를 영역이 없으면 `None`.
    pub(super) fn cropped_preview(&self) -> Option<AnyElement> {
        let Load::Ready(loaded) = &self.load else {
            return None;
        };
        let area = self.crop?;
        let size = loaded.size();
        let preview = loaded.preview.clone();
        Some(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let shown = fit(bounds, (area.width(), area.height()));
                    let scale = f32::from(shown.size.width) / area.width().max(1.0);
                    let image = Bounds::new(
                        point(
                            shown.origin.x - px(area.left * scale),
                            shown.origin.y - px(area.top * scale),
                        ),
                        gpui_kit::gpui::size(px(size.0 as f32 * scale), px(size.1 as f32 * scale)),
                    );
                    window
                        .paint_image(shown, image, Corners::default(), preview, 0, false)
                        .ok();
                },
            )
            .size_full()
            .into_any_element(),
        )
    }

    /// 이미지와 영역을 그리고 마우스를 받는 칸.
    fn render_canvas(&self, loaded: &Loaded, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity().downgrade();
        let preview = loaded.preview.clone();
        let size = loaded.size();
        let (crop, range, target, drag) = (self.crop, self.range, self.target, self.drag);
        let busy = self.magic.is_some();
        let range_color = pal.tint_foreground;
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, _| {
                let placed = fit(bounds, (size.0 as f32, size.1 as f32));
                window
                    .paint_image(placed, placed, Corners::default(), preview, 0, false)
                    .ok();

                if let Some(area) = range {
                    let shown = to_screen(area, placed, size);
                    window.paint_quad(fill(shown, range_color.opacity(0.08)));
                    window.paint_quad(quad(
                        shown,
                        px(0.),
                        transparent_black(),
                        px(1.5),
                        range_color,
                        BorderStyle::Dashed,
                    ));
                    if target == Target::Range {
                        paint_handles(shown, range_color, window);
                    }
                }
                if let Some(area) = crop {
                    let shown = to_screen(area, placed, size);
                    // 자를 영역 밖을 어둡게 덮는다.
                    let shade = hsla(0., 0., 0., 0.5);
                    for part in outside(placed, shown) {
                        window.paint_quad(fill(part, shade));
                    }
                    window.paint_quad(outline(shown, white(), BorderStyle::Solid));
                    if target == Target::Crop {
                        paint_handles(shown, white(), window);
                    }
                }

                // 커서: 끄는 중이면 그 모양, 아니면 가리킨 자리에 따라.
                let active = match target {
                    Target::Crop => crop,
                    Target::Range => range,
                };
                let hit_at = move |position: Point<Pixels>| {
                    active.and_then(|area| hit_test(to_screen(area, placed, size), position))
                };
                let hovered = hit_at(window.mouse_position());
                let cursor = match drag {
                    Some(drag) => drag.cursor(),
                    None if busy => CursorStyle::Arrow,
                    None => match hovered {
                        Some(Hit::Move) => CursorStyle::OpenHand,
                        Some(Hit::Resize(edges)) => edges.cursor(),
                        None => CursorStyle::Crosshair,
                    },
                };
                window.set_cursor_style(cursor, &hitbox);

                window.on_mouse_event({
                    let this = this.clone();
                    let hitbox = hitbox.clone();
                    move |event: &MouseDownEvent, phase, window, cx| {
                        if phase != DispatchPhase::Bubble
                            || event.button != MouseButton::Left
                            || !hitbox.is_hovered(window)
                        {
                            return;
                        }
                        window.capture_pointer(hitbox.id);
                        cx.stop_propagation();
                        this.update(cx, |this, cx| this.press(event.position, placed, cx))
                            .ok();
                    }
                });
                window.on_mouse_event({
                    let this = this.clone();
                    let hitbox = hitbox.clone();
                    move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }
                        let dragging = this
                            .update(cx, |this, cx| {
                                let dragging = this.drag.is_some();
                                this.drag_to(event.position, placed, cx);
                                dragging
                            })
                            .unwrap_or(false);
                        if !dragging
                            && hitbox.is_hovered(window)
                            && hit_at(event.position) != hovered
                        {
                            // 가리킨 자리가 바뀌면 커서를 다시 정하도록 다시 그린다.
                            window.refresh();
                        }
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                        this.update(cx, |this, cx| this.release(cx)).ok();
                    }
                });
            },
        )
        .size_full()
        .into_any_element()
    }
}

impl Render for ImageCropper {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = Palette::from_theme(cx.theme());
        let ready = matches!(self.load, Load::Ready(_));
        let busy = self.magic.is_some();
        let entity = cx.entity().downgrade();
        let modes = TabBar::new("image-crop-target")
            .segmented()
            .small()
            .selected_index(match self.target {
                Target::Crop => 0,
                Target::Range => 1,
            })
            .on_click(move |index: &usize, _, cx| {
                let target = if *index == 0 {
                    Target::Crop
                } else {
                    Target::Range
                };
                entity
                    .update(cx, |this, cx| this.set_target(target, cx))
                    .ok();
            })
            .child(
                Tab::new()
                    .icon(icons::crop())
                    .label(t!("insert.image.crop_mode")),
            )
            .child(
                Tab::new()
                    .icon(icons::crop_range())
                    .label(t!("insert.image.range_mode")),
            );
        let toolbar = div()
            .flex()
            .items_center()
            .gap_2()
            .child(modes)
            .child(div().flex_1())
            .child(
                Button::new("image-crop-magic")
                    .small()
                    .icon(icons::magic_crop())
                    .label(t!("insert.image.magic_crop"))
                    .loading(busy)
                    .disabled(!ready || busy)
                    .on_click(cx.listener(|this, _, _, cx| this.magic_crop(cx))),
            )
            .child(
                Button::new("image-crop-reset")
                    .small()
                    .ghost()
                    .icon(icons::reset())
                    .tooltip(t!("insert.image.crop_reset"))
                    .disabled(!ready || busy || (self.crop.is_none() && self.range.is_none()))
                    .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
            )
            .child(
                Button::new("image-crop-done")
                    .small()
                    .primary()
                    .label(t!("insert.image.crop_done"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(CropEvent::Done))),
            );

        let body = match &self.load {
            Load::Ready(loaded) => self.render_canvas(loaded, pal, cx),
            Load::Loading => centered_note(t!("insert.image.crop_loading").into(), pal.muted),
            Load::Failed => centered_note(t!("insert.image.crop_load_failed").into(), pal.danger),
        };
        let frame = div()
            .relative()
            .w_full()
            .h(px(EDITOR_HEIGHT))
            .rounded_md()
            .overflow_hidden()
            .border_1()
            .border_color(pal.panel_border)
            .bg(pal.panel)
            .child(body)
            .when(busy, |this| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(pal.background.opacity(0.5))
                        .text_sm()
                        .text_color(pal.foreground)
                        .child(t!("insert.image.magic_running")),
                )
            });

        let (message, color) = match &self.note {
            Some(note) => (note.clone(), pal.danger),
            None => match self.target {
                Target::Crop => (t!("insert.image.crop_hint").into(), pal.muted),
                Target::Range => (t!("insert.image.range_hint").into(), pal.muted),
            },
        };
        let size = self
            .crop()
            .map(|rect| format!("{} × {}", rect.width, rect.height));
        let status = div()
            .flex()
            .items_start()
            .gap_2()
            .text_xs()
            .child(div().flex_1().min_w_0().text_color(color).child(message))
            .when(self.range.is_some(), |this| {
                this.child(
                    Button::new("image-crop-clear-range")
                        .xsmall()
                        .ghost()
                        .label(t!("insert.image.range_clear"))
                        .disabled(busy)
                        .on_click(
                            cx.listener(|this, _, _, cx| this.set_area(Target::Range, None, cx)),
                        ),
                )
            })
            .when_some(size, |this, size| {
                this.child(div().flex_shrink_0().text_color(pal.muted).child(size))
            });

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(toolbar)
            .child(frame)
            .child(status)
    }
}

fn centered_note(text: SharedString, color: Hsla) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// 이미지를 풀고 화면용 미리보기(BGRA)를 만든다.
fn load(path: &Path) -> Option<Loaded> {
    let image = image_crop::decode_oriented(path)?;
    let preview = if image.width().max(image.height()) > PREVIEW_SIDE {
        image.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE)
    } else {
        image.clone()
    };
    let mut rgba = preview.into_rgba8();
    // gpui는 BGRA를 받는다.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Loaded {
        image: Arc::new(image),
        preview: Arc::new(RenderImage::new([image::Frame::new(rgba)])),
    })
}

/// `size` 비율을 지켜 `bounds` 안 가운데에 맞춘 자리.
fn fit(bounds: Bounds<Pixels>, size: (f32, f32)) -> Bounds<Pixels> {
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let scale = (bw / size.0.max(1.0)).min(bh / size.1.max(1.0));
    let (w, h) = (size.0 * scale, size.1 * scale);
    Bounds::new(
        point(
            bounds.origin.x + px((bw - w) / 2.0),
            bounds.origin.y + px((bh - h) / 2.0),
        ),
        gpui_kit::gpui::size(px(w), px(h)),
    )
}

/// 화면 자리를 이미지 픽셀로. 이미지 밖이면 가장자리로 붙인다.
fn to_image(position: Point<Pixels>, placed: Bounds<Pixels>, size: (u32, u32)) -> (f32, f32) {
    let scale = size.0 as f32 / f32::from(placed.size.width).max(1.0);
    let x = f32::from(position.x - placed.origin.x) * scale;
    let y = f32::from(position.y - placed.origin.y) * scale;
    (x.clamp(0.0, size.0 as f32), y.clamp(0.0, size.1 as f32))
}

/// 이미지 영역을 화면 자리로.
fn to_screen(area: Area, placed: Bounds<Pixels>, size: (u32, u32)) -> Bounds<Pixels> {
    let scale = f32::from(placed.size.width) / (size.0 as f32).max(1.0);
    Bounds::new(
        point(
            placed.origin.x + px(area.left * scale),
            placed.origin.y + px(area.top * scale),
        ),
        gpui_kit::gpui::size(px(area.width() * scale), px(area.height() * scale)),
    )
}

/// 화면의 영역(`shown`)에서 `position`이 가리키는 것. 가장자리 가까이면 그 변을, 안이면 옮기기.
fn hit_test(shown: Bounds<Pixels>, position: Point<Pixels>) -> Option<Hit> {
    let (x, y) = (f32::from(position.x), f32::from(position.y));
    let left = f32::from(shown.origin.x);
    let top = f32::from(shown.origin.y);
    let right = left + f32::from(shown.size.width);
    let bottom = top + f32::from(shown.size.height);
    let inside_x = x >= left - EDGE_HIT && x <= right + EDGE_HIT;
    let inside_y = y >= top - EDGE_HIT && y <= bottom + EDGE_HIT;
    if !inside_x || !inside_y {
        return None;
    }
    // 작은 영역에서는 가까운 변 하나만 잡는다.
    let near = |value: f32, edge: f32, other: f32| {
        (value - edge).abs() <= EDGE_HIT && (value - edge).abs() < (value - other).abs()
    };
    let edges = Edges {
        left: near(x, left, right),
        right: near(x, right, left),
        top: near(y, top, bottom),
        bottom: near(y, bottom, top),
    };
    if edges != Edges::default() {
        return Some(Hit::Resize(edges));
    }
    (x > left && x < right && y > top && y < bottom).then_some(Hit::Move)
}

/// 잡은 자리(`grab`, 영역 왼쪽 위에서의 거리)를 지켜 `point`로 옮긴다. 이미지 밖으로 나가지 않는다.
fn moved(start: Area, grab: (f32, f32), point: (f32, f32), size: (u32, u32)) -> Area {
    let (w, h) = (start.width(), start.height());
    let left = (point.0 - grab.0).clamp(0.0, (size.0 as f32 - w).max(0.0));
    let top = (point.1 - grab.1).clamp(0.0, (size.1 as f32 - h).max(0.0));
    Area {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

/// 잡은 변을 `point`로 옮긴다. 맞은편 변을 넘지 않고 변이 `min`보다 작아지지 않는다.
fn resized(start: Area, edges: Edges, point: (f32, f32), min: f32) -> Area {
    let mut area = start;
    if edges.left {
        area.left = point.0.min(area.right - min).max(0.0);
    }
    if edges.right {
        area.right = point.0.max(area.left + min);
    }
    if edges.top {
        area.top = point.1.min(area.bottom - min).max(0.0);
    }
    if edges.bottom {
        area.bottom = point.1.max(area.top + min);
    }
    area
}

/// `outer`에서 `inner`를 뺀 네 조각(위·아래·왼쪽·오른쪽).
fn outside(outer: Bounds<Pixels>, inner: Bounds<Pixels>) -> [Bounds<Pixels>; 4] {
    let top = Bounds::from_corners(outer.origin, point(outer.right(), inner.top()));
    let bottom = Bounds::from_corners(point(outer.left(), inner.bottom()), outer.bottom_right());
    let left = Bounds::from_corners(
        point(outer.left(), inner.top()),
        point(inner.left(), inner.bottom()),
    );
    let right = Bounds::from_corners(
        point(inner.right(), inner.top()),
        point(outer.right(), inner.bottom()),
    );
    [top, bottom, left, right]
}

/// 영역의 네 모서리와 네 변 가운데에 손잡이를 그린다.
fn paint_handles(shown: Bounds<Pixels>, color: Hsla, window: &mut Window) {
    let half = px(HANDLE_SIZE / 2.0);
    let (left, right, top, bottom) = (shown.left(), shown.right(), shown.top(), shown.bottom());
    let (cx, cy) = (shown.center().x, shown.center().y);
    for (x, y) in [
        (left, top),
        (cx, top),
        (right, top),
        (left, cy),
        (right, cy),
        (left, bottom),
        (cx, bottom),
        (right, bottom),
    ] {
        let handle = Bounds::new(
            point(x - half, y - half),
            gpui_kit::gpui::size(px(HANDLE_SIZE), px(HANDLE_SIZE)),
        );
        window.paint_quad(quad(
            handle,
            px(1.),
            color,
            px(1.),
            hsla(0., 0., 0., 0.6),
            BorderStyle::Solid,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{Area, CropRect, Edges, Hit, fit, hit_test, moved, resized, to_image, to_screen};
    use gpui_kit::gpui::{Bounds, Pixels, point, px};

    fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), gpui_kit::gpui::size(px(w), px(h)))
    }

    #[test]
    fn fits_and_maps_between_screen_and_image() {
        // 2000×1000 이미지를 400×400 칸에 넣으면 400×200으로 가운데에 놓인다.
        let placed = fit(bounds(10., 20., 400., 400.), (2000., 1000.));
        assert_eq!(placed, bounds(10., 120., 400., 200.));
        assert_eq!(
            to_image(point(px(110.), px(170.)), placed, (2000, 1000)),
            (500., 250.)
        );
        // 이미지 밖은 가장자리로 붙인다.
        assert_eq!(
            to_image(point(px(0.), px(500.)), placed, (2000, 1000)),
            (0., 1000.)
        );
        let area = Area {
            left: 500.,
            top: 250.,
            right: 1000.,
            bottom: 500.,
        };
        assert_eq!(
            to_screen(area, placed, (2000, 1000)),
            bounds(110., 170., 100., 50.)
        );
    }

    #[test]
    fn hits_edges_corners_and_inside() {
        let shown = bounds(100., 100., 200., 100.);
        let at = |x: f32, y: f32| hit_test(shown, point(px(x), px(y)));
        assert_eq!(
            at(101., 102.),
            Some(Hit::Resize(Edges {
                left: true,
                top: true,
                ..Default::default()
            }))
        );
        assert_eq!(
            at(298., 150.),
            Some(Hit::Resize(Edges {
                right: true,
                ..Default::default()
            }))
        );
        assert_eq!(at(200., 150.), Some(Hit::Move));
        assert_eq!(at(50., 150.), None);
    }

    #[test]
    fn moves_inside_the_image_and_resizes_with_a_minimum() {
        let start = Area {
            left: 10.,
            top: 10.,
            right: 60.,
            bottom: 40.,
        };
        // 오른쪽 아래로 멀리 끌어도 이미지 안에 머문다.
        assert_eq!(
            moved(start, (5., 5.), (500., 500.), (100, 100)),
            Area {
                left: 50.,
                top: 70.,
                right: 100.,
                bottom: 100.,
            }
        );
        // 왼쪽 변을 오른쪽 변 너머로 끌면 최소 폭에서 멈춘다.
        let edges = Edges {
            left: true,
            ..Default::default()
        };
        assert_eq!(resized(start, edges, (90., 0.), 8.).left, 52.);
        assert_eq!(
            Area::from_points((30., 5.), (10., 25.)),
            Area {
                left: 10.,
                top: 5.,
                right: 30.,
                bottom: 25.,
            }
        );
    }

    #[test]
    fn rounds_to_a_pixel_rect_inside_the_image() {
        let area = Area {
            left: -0.4,
            top: 2.6,
            right: 120.2,
            bottom: 3.0,
        };
        assert_eq!(area.to_crop((100, 50)), CropRect::new(0, 3, 100, 1));
    }
}
