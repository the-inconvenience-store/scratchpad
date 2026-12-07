use std::{
    cell::Cell,
    collections::HashMap,
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context as _, Result};
use gpui::{
    AppContext as _, Context, HeadlessAppContext, ImageSource, IntoElement, ParentElement as _,
    Render, RenderImage, Styled as _, Window, div, px, size,
};
use gpui_component::ActiveTheme as _;
use gpui_component_assets::Assets;
use gpui_whiteboard::{
    BoardThumbnailView, Camera, ElementKind, LocalThumbnailSnapshot, LocalThumbnailSpec, Scene,
};
use image::{DynamicImage, Frame, ImageFormat, ImageReader, Limits, RgbaImage};
use resvg::{tiny_skia, usvg};
use serde::{Deserialize, Serialize};

use crate::{
    theme_preferences::{ThemePreference, install_bundled_themes},
    whiteboard::style_from_theme,
};

const MAX_POINTS: f32 = 1024.0;
const MAX_WORLD_SPAN: f32 = 10_240.0;
const MAX_ASSET_EDGE: u32 = 4096;
const MAX_ASSET_BYTES: u64 = 8 * 1024 * 1024;
const ASSET_PIXEL_BUDGET: u64 = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct WhiteboardRenderInput {
    pub document: String,
    pub board: String,
    pub revision: String,
    pub bounds: [f32; 4],
    pub scene: Scene,
    pub assets: PathBuf,
    pub theme: ThemePreference,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WhiteboardRenderReport {
    document: String,
    board: String,
    revision: String,
    output: String,
    world_bounds: [f32; 4],
    width_px: u32,
    height_px: u32,
    pixels_per_world_unit: f32,
}

pub(crate) fn supported_region([x, y, w, h]: [f32; 4]) -> bool {
    crate::whiteboard_cli::valid_region([x, y, w, h])
        && x + w > x
        && y + h > y
        && w.max(h) <= MAX_WORLD_SPAN
}

struct RegionView {
    width: f32,
    height: f32,
    board: gpui::Entity<BoardThumbnailView>,
}

impl Render for RegionView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(self.width))
            .h(px(self.height))
            .overflow_hidden()
            .child(self.board.clone())
    }
}

impl WhiteboardRenderInput {
    pub(crate) fn render(mut self, output: &Path) -> Result<WhiteboardRenderReport> {
        anyhow::ensure!(
            supported_region(self.bounds),
            "invalid Whiteboard render bounds"
        );
        let [x, y, w, h] = self.bounds;
        let zoom = (MAX_POINTS / w.max(h)).min(1.0);
        let points = [w * zoom, h * zoom];
        let region = [x, y, x + w, y + h];
        let images = load_images(&self.scene, region, &self.assets)?;
        let snapshot = LocalThumbnailSnapshot {
            scene: self.scene,
            spec: LocalThumbnailSpec {
                anchor_element_id: None,
                focus_bounds: region,
                scene_bounds: None,
                camera: Camera { x, y, zoom },
            },
        };
        let platform = gpui_platform::current_platform(true);
        // Use the same Metal renderer and font system as the GUI, without an
        // AppKit window or a second renderer for board geometry.
        let mut cx = HeadlessAppContext::with_platform(
            platform.text_system(),
            Arc::new(Assets),
            gpui_platform::current_headless_renderer,
        );
        let style = cx.update(|cx| -> Result<_> {
            gpui_component::init(cx);
            install_bundled_themes(cx)?;
            self.theme.validate(cx);
            self.theme.apply(cx);
            Ok(style_from_theme(cx.theme()))
        })?;
        let factor = Cell::new(1.0);
        let window = cx.open_window(
            size(px(points[0].ceil()), px(points[1].ceil())),
            |window, cx| {
                factor.set(window.scale_factor());
                let board = cx.new(|_| {
                    let mut view =
                        BoardThumbnailView::new(snapshot, Rc::new(move || style.clone()));
                    if !images.is_empty() {
                        view.set_on_image(Rc::new(move |source, rotation, _, _| {
                            images
                                .get(source)
                                .and_then(|turns| turns[quarter_turn(rotation)].clone())
                        }));
                    }
                    view
                });
                cx.new(|_| RegionView {
                    width: points[0],
                    height: points[1],
                    board,
                })
            },
        )?;
        cx.run_until_parked();
        let png = cx.capture_screenshot(window.into())?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut staging = tempfile::NamedTempFile::new_in(parent)
            .context("could not stage the PNG next to the output path")?;
        png.write_to(staging.as_file_mut(), ImageFormat::Png)?;
        staging
            .persist_noclobber(output)
            .context("could not write PNG; choose a new output path")?;
        Ok(WhiteboardRenderReport {
            document: self.document,
            board: self.board,
            revision: self.revision,
            output: output.to_string_lossy().into_owned(),
            world_bounds: self.bounds,
            width_px: png.width(),
            height_px: png.height(),
            pixels_per_world_unit: zoom * factor.get(),
        })
    }
}

fn quarter_turn(rotation: f32) -> usize {
    ((rotation / std::f32::consts::FRAC_PI_2).round() as i32).rem_euclid(4) as usize
}

fn load_images(
    scene: &Scene,
    [left, top, right, bottom]: [f32; 4],
    root: &Path,
) -> Result<HashMap<String, [Option<ImageSource>; 4]>> {
    let mut images = HashMap::<String, [Option<ImageSource>; 4]>::new();
    let mut root_path = None;
    let mut remaining_pixels = ASSET_PIXEL_BUDGET;
    for element in &scene.elements {
        let ElementKind::Image(geometry) = &element.kind else {
            continue;
        };
        let (x0, y0, x1, y1) = element.world_bounds();
        if x1 < left || x0 > right || y1 < top || y0 > bottom {
            continue;
        }
        let turns = images.entry(geometry.src.clone()).or_default();
        let turn = quarter_turn(geometry.rotation);
        if turns[turn].is_some() {
            continue;
        }
        if root_path.is_none() {
            root_path = Some(
                root.canonicalize()
                    .context("managed Whiteboard assets are missing")?,
            );
        }
        let path = Path::new(&geometry.src)
            .canonicalize()
            .with_context(|| format!("missing managed asset on el_{}", element.id))?;
        anyhow::ensure!(
            root_path
                .as_ref()
                .is_some_and(|root| path.starts_with(root)),
            "el_{} does not refer to a managed Whiteboard asset",
            element.id
        );
        let metadata = path.metadata()?;
        anyhow::ensure!(
            metadata.is_file() && metadata.len() <= MAX_ASSET_BYTES,
            "el_{} exceeds the 8 MiB asset limit",
            element.id
        );
        let file = File::open(&path)?;
        let image = if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
        {
            decode_svg(file, remaining_pixels)
        } else {
            decode_raster(file, remaining_pixels)
        }
        .with_context(|| format!("could not render managed asset on el_{}", element.id))?;
        remaining_pixels -= u64::from(image.width()) * u64::from(image.height());
        let mut bitmap = match turn {
            1 => image.rotate90().into_rgba8(),
            2 => image.rotate180().into_rgba8(),
            3 => image.rotate270().into_rgba8(),
            _ => image.into_rgba8(),
        };
        for pixel in bitmap.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        turns[turn] = Some(ImageSource::Render(Arc::new(RenderImage::new([
            Frame::new(bitmap),
        ]))));
    }
    Ok(images)
}

fn decode_raster(file: File, remaining_pixels: u64) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_ASSET_EDGE);
    limits.max_image_height = Some(MAX_ASSET_EDGE);
    limits.max_alloc = Some(remaining_pixels * 4);
    reader.limits(limits);
    let image = reader.decode()?;
    anyhow::ensure!(
        u64::from(image.width()) * u64::from(image.height()) <= remaining_pixels,
        "Whiteboard image pixel budget exceeded"
    );
    Ok(image)
}

fn decode_svg(file: File, remaining_pixels: u64) -> Result<DynamicImage> {
    let mut text = String::new();
    file.take(MAX_ASSET_BYTES + 1).read_to_string(&mut text)?;
    anyhow::ensure!(
        text.len() as u64 <= MAX_ASSET_BYTES,
        "SVG exceeds the asset byte limit"
    );
    static FONTS: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    });
    let referenced_resource = AtomicBool::new(false);
    let options = usvg::Options {
        fontdb: Arc::clone(&FONTS),
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| {
                referenced_resource.store(true, Ordering::Relaxed);
                None
            }),
            resolve_string: Box::new(|_, _| {
                referenced_resource.store(true, Ordering::Relaxed);
                None
            }),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(&text, &options)?;
    anyhow::ensure!(
        !referenced_resource.load(Ordering::Relaxed),
        "SVG assets must be self-contained vector graphics without embedded or external bitmaps"
    );
    let source = tree.size();
    let scale = (MAX_ASSET_EDGE as f32 / source.width().max(source.height())).min(2.0);
    let width = (source.width() * scale).ceil() as u32;
    let height = (source.height() * scale).ceil() as u32;
    anyhow::ensure!(
        u64::from(width) * u64::from(height) <= remaining_pixels,
        "Whiteboard image pixel budget exceeded"
    );
    let mut pixmap =
        tiny_skia::Pixmap::new(width, height).context("invalid rendered SVG dimensions")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut pixels = pixmap.take();
    for pixel in pixels.chunks_exact_mut(4) {
        let alpha = u16::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for value in &mut pixel[..3] {
                *value = ((u16::from(*value) * 255 + alpha / 2) / alpha) as u8;
            }
        }
    }
    Ok(RgbaImage::from_raw(width, height, pixels)
        .context("invalid SVG image buffer")?
        .into())
}
