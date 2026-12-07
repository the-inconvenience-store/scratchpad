use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{Cursor, Read as _, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_whiteboard::{Element, ElementKind, ImageGeom, Scene};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    model::{Block, BlockKind, contains_block_marker},
    store::Store,
    whiteboard_apply::{AppliedPatch, BoardPlan, GuardedApply},
    workspace::{DocumentResponse, DocumentResult, parse_id, parse_revision},
};

pub(crate) const ASSET_LIMIT: usize = 3 * 1024 * 1024;
pub(crate) const BUNDLE_LIMIT: usize = 6 * 1024 * 1024;
const PORTABLE_PNG_LIMIT: usize = BUNDLE_LIMIT / 4 * 3;
const MANAGED_SOURCE_LIMIT: usize = 8 * 1024 * 1024;
const BUNDLE_PIXEL_LIMIT: u64 = 32 * 1024 * 1024;
const MAX_ELEMENT_ID: u64 = i64::MAX as u64;
const PIXEL_LIMIT: u64 = 12 * 1024 * 1024;
const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bundle {
    #[schemars(range(min = 1, max = 1))]
    version: u32,
    pub(crate) title: String,
    blocks: Vec<PortableBlock>,
    /// Portable asset IDs mapped to base64-encoded PNG bytes.
    assets: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PortableBlock {
    Text {
        body: String,
        syntax: String,
        syntax_manually_selected: bool,
    },
    Whiteboard {
        /// Native scene, with images referencing IDs from the bundle's asset map.
        #[schemars(with = "serde_json::Value")]
        scene: Scene,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum ExportCommand {
    ExportPortableDocument { document: String },
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ExportReceipt {
    pub export: ExportReport,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ExportReport {
    document: String,
    revision: String,
    output: String,
    assets: usize,
}

pub(crate) struct PortableSnapshot {
    pub(crate) owner: i64,
    pub(crate) title: String,
    pub(crate) revision: String,
    pub(crate) blocks: Vec<Block>,
}

impl ExportCommand {
    pub(crate) fn reads_document(&self, id: i64) -> bool {
        let Self::ExportPortableDocument { document } = self;
        parse_id(document, "doc_") == Some(id)
    }

    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse> {
        let Self::ExportPortableDocument { document } = self;
        let Some(id) = parse_id(&document, "doc_") else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a document ID from sp doc list",
            ));
        };
        let Some(PortableSnapshot {
            owner,
            title,
            revision,
            blocks,
        }) = store.portable_document_snapshot(id)?
        else {
            return Ok(DocumentResponse::error("not_found", "document not found"));
        };
        match Bundle::capture(owner, title, blocks, &store.whiteboard_assets_path()) {
            Ok(bundle) => Ok(DocumentResponse::new(DocumentResult::PortableBundle {
                document,
                revision,
                bundle,
            })),
            Err(error) => Ok(DocumentResponse::error(
                "export_error",
                format!("{error:#}"),
            )),
        }
    }
}

struct LimitedWriter<W> {
    writer: W,
    remaining: usize,
}
impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other(
                "portable bundle exceeds the 6 MiB limit",
            ));
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

impl Bundle {
    fn capture(owner: i64, title: String, blocks: Vec<Block>, root: &Path) -> Result<Self> {
        let mut bundle = Self {
            version: FORMAT_VERSION,
            title,
            blocks: Vec::with_capacity(blocks.len()),
            assets: BTreeMap::new(),
        };
        let mut ids = HashMap::<PathBuf, String>::new();
        let mut asset_bytes = 0;
        let mut asset_pixels = 0;
        for block in blocks.into_iter().filter(|block| block.id.is_some()) {
            bundle.blocks.push(match block.kind {
                BlockKind::Text => PortableBlock::Text {
                    body: block.body,
                    syntax: block.syntax,
                    syntax_manually_selected: block.syntax_manually_selected,
                },
                BlockKind::Whiteboard => {
                    let mut scene: Scene = serde_json::from_str(&block.body)?;
                    for element in &mut scene.elements {
                        match &mut element.kind {
                            ElementKind::Image(image) => {
                                let managed = root
                                    .canonicalize()
                                    .context("managed Whiteboard asset directory is missing")?;
                                let path = Path::new(&image.src)
                                    .canonicalize()
                                    .context("a managed Whiteboard image is missing")?;
                                ensure!(
                                    path.starts_with(managed) && path.is_file(),
                                    "Whiteboard image is not a managed workspace asset"
                                );
                                let id = match ids.entry(path) {
                                    std::collections::hash_map::Entry::Occupied(entry) => {
                                        entry.into_mut()
                                    }
                                    std::collections::hash_map::Entry::Vacant(entry) => {
                                        let path = entry.key();
                                        let (bytes, pixels) = portable_png(path)?;
                                        let id = asset_id(&bytes);
                                        if !bundle.assets.contains_key(&id) {
                                            asset_bytes += bytes.len().div_ceil(3) * 4;
                                            asset_pixels += pixels;
                                            ensure!(
                                                asset_pixels <= BUNDLE_PIXEL_LIMIT,
                                                "portable bundle exceeds the decoded image budget"
                                            );
                                            ensure!(
                                                asset_bytes <= BUNDLE_LIMIT,
                                                "portable bundle exceeds the 6 MiB limit"
                                            );
                                            bundle
                                                .assets
                                                .insert(id.clone(), STANDARD.encode(&bytes));
                                        }
                                        entry.insert(id)
                                    }
                                };
                                image.src.clone_from(id);
                            }
                            // A bundle represents one document, never another workspace row.
                            ElementKind::Embed(card) => {
                                card.page_id = i64::from(card.page_id == owner)
                            }
                            _ => {}
                        }
                    }
                    PortableBlock::Whiteboard { scene }
                }
            });
        }
        bundle.validate()?;
        bundle.write(std::io::sink())?;
        Ok(bundle)
    }

    pub(crate) fn write(&self, writer: impl Write) -> Result<()> {
        serde_json::to_writer(
            LimitedWriter {
                writer,
                remaining: BUNDLE_LIMIT,
            },
            self,
        )?;
        Ok(())
    }

    pub(crate) fn fingerprint(&self) -> Result<[u8; 32]> {
        struct HashWriter(Sha256);
        impl Write for HashWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = HashWriter(Sha256::new());
        self.write(&mut writer)?;
        Ok(writer.0.finalize().into())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.version == FORMAT_VERSION,
            "unsupported portable document version"
        );
        ensure!(
            !self.title.trim().is_empty() && self.title.len() <= 1024,
            "invalid portable document title"
        );
        let mut required = std::collections::HashSet::new();
        for block in &self.blocks {
            match block {
                PortableBlock::Text { body, syntax, .. } => {
                    ensure!(
                        !contains_block_marker(body),
                        "portable text Block contains a reserved separator"
                    );
                    ensure!(
                        !syntax.is_empty() && syntax.len() <= 128,
                        "invalid portable Block syntax"
                    );
                }
                PortableBlock::Whiteboard { scene } => {
                    validate_scene(scene)?;
                    for element in &scene.elements {
                        if let ElementKind::Image(image) = &element.kind {
                            required.insert(image.src.as_str());
                        }
                        if let ElementKind::Embed(card) = &element.kind {
                            ensure!(
                                (0..=1).contains(&card.page_id),
                                "invalid portable document link"
                            );
                        }
                    }
                }
            }
        }
        ensure!(
            required.len() == self.assets.len()
                && required.iter().all(|id| self.assets.contains_key(*id)),
            "a Whiteboard image has no matching portable asset or the bundle contains unused assets"
        );
        Ok(())
    }

    pub(crate) fn validate_assets(&self) -> Result<Vec<(&str, Vec<u8>)>> {
        let mut validated = Vec::with_capacity(self.assets.len());
        let mut pixels = BUNDLE_PIXEL_LIMIT;
        for (id, encoded) in &self.assets {
            let bytes = decode_bytes(encoded, PORTABLE_PNG_LIMIT)?;
            ensure!(
                asset_id(&bytes) == *id
                    && image::guess_format(&bytes).ok() == Some(ImageFormat::Png),
                "portable asset bytes do not match their PNG ID"
            );
            let image = raster_with_budget(&bytes, pixels.min(PIXEL_LIMIT))?;
            pixels -= u64::from(image.width()) * u64::from(image.height());
            validated.push((id.as_str(), bytes));
        }
        Ok(validated)
    }

    pub(crate) fn into_blocks(
        self,
        document_row: i64,
        paths: &HashMap<String, String>,
    ) -> Result<Vec<Block>> {
        self.blocks
            .into_iter()
            .map(|block| {
                Ok(match block {
                    PortableBlock::Text {
                        body,
                        syntax,
                        syntax_manually_selected,
                    } => Block {
                        body,
                        syntax,
                        syntax_manually_selected,
                        ..Block::empty_text()
                    },
                    PortableBlock::Whiteboard { mut scene } => {
                        for element in &mut scene.elements {
                            match &mut element.kind {
                                ElementKind::Image(image) => {
                                    image.src = paths
                                        .get(&image.src)
                                        .context("portable image dependency is missing")?
                                        .clone()
                                }
                                ElementKind::Embed(card) => {
                                    if card.page_id == 1 {
                                        card.page_id = document_row;
                                    } else {
                                        card.page_id = 0;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Block {
                            kind: BlockKind::Whiteboard,
                            body: serde_json::to_string(&scene)?,
                            ..Block::empty_text()
                        }
                    }
                })
            })
            .collect()
    }

    pub(crate) fn export_to(
        self,
        document: String,
        revision: String,
        path: &Path,
    ) -> Result<ExportReceipt> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        self.write(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(path)
            .context("choose a new portable bundle output path")?;
        Ok(ExportReceipt {
            export: ExportReport {
                document,
                revision,
                output: path.to_string_lossy().into_owned(),
                assets: self.assets.len(),
            },
        })
    }
}

fn validate_scene(scene: &Scene) -> Result<()> {
    ensure!(
        (0.1..=8.).contains(&scene.camera.zoom)
            && scene.camera.x.is_finite()
            && scene.camera.y.is_finite(),
        "invalid Whiteboard camera"
    );
    let mut by_id = HashMap::with_capacity(scene.elements.len());
    for element in &scene.elements {
        let (left, top, right, bottom) = element.world_bounds();
        ensure!(
            element.id <= MAX_ELEMENT_ID && by_id.insert(element.id, element).is_none(),
            "portable Whiteboard has duplicate or exhausted element IDs"
        );
        ensure!(
            [left, top, right, bottom]
                .into_iter()
                .all(|x| x.is_finite() && x.abs() <= 1_000_000.),
            "portable Whiteboard has out-of-bounds geometry"
        );
        let text = match &element.kind {
            ElementKind::Text(text) => text.content.as_str(),
            _ => element.label.as_deref().unwrap_or_default(),
        };
        let mut end = 0;
        for span in &element.styles {
            ensure!(
                end <= span.start
                    && span.start < span.end
                    && text.is_char_boundary(span.start)
                    && text.is_char_boundary(span.end),
                "invalid Whiteboard text styles"
            );
            end = span.end;
        }
        if let ElementKind::Image(image) = &element.kind {
            ensure!(
                image.w > 0. && image.h > 0.,
                "invalid Whiteboard image dimensions"
            );
        }
    }
    ensure!(
        scene.next_element_id <= MAX_ELEMENT_ID,
        "portable Whiteboard element IDs are exhausted"
    );
    let mut depths = HashMap::<u64, usize>::new();
    for element in &scene.elements {
        if let ElementKind::Line(segment) | ElementKind::Arrow(segment) = &element.kind {
            for anchor in [segment.start_anchor, segment.end_anchor]
                .into_iter()
                .flatten()
            {
                ensure!(
                    by_id.get(&anchor.element_id).is_some_and(|target| target
                        .connector_position(anchor.connector)
                        .is_some()),
                    "portable Whiteboard contains an unresolved connector"
                );
            }
        }
        if element.mindmap.is_some() && !depths.contains_key(&element.id) {
            let mut cursor = Some(element.id);
            let mut chain = Vec::new();
            let mut depth = 0;
            while let Some(id) = cursor {
                if let Some(&known) = depths.get(&id) {
                    depth = known;
                    break;
                }
                ensure!(
                    !chain.contains(&id),
                    "portable Whiteboard contains a cyclic mind map"
                );
                ensure!(
                    chain.len() < 64,
                    "portable Whiteboard mind map exceeds 64 levels"
                );
                chain.push(id);
                cursor = by_id
                    .get(&id)
                    .and_then(|node| node.mindmap)
                    .context("portable Whiteboard contains a missing mind-map parent")?
                    .parent;
            }
            ensure!(
                depth + chain.len() <= 64,
                "portable Whiteboard mind map exceeds 64 levels"
            );
            for id in chain.into_iter().rev() {
                depth += 1;
                depths.insert(id, depth);
            }
        }
    }
    Ok(())
}

pub(crate) fn read_limited(reader: impl std::io::Read, max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "input exceeds the {max}-byte limit");
    Ok(bytes)
}

fn portable_png(path: &Path) -> Result<(Vec<u8>, u64)> {
    let file = File::open(path)?;
    let (decoded, raw_png) = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
    {
        (
            crate::whiteboard_render::decode_svg(file, PIXEL_LIMIT)?,
            None,
        )
    } else {
        let raw = read_limited(file, MANAGED_SOURCE_LIMIT)?;
        let decoded = raster(&raw)?;
        (
            decoded,
            (image::guess_format(&raw).ok() == Some(ImageFormat::Png)).then_some(raw),
        )
    };
    let pixels = u64::from(decoded.width()) * u64::from(decoded.height());
    let bytes = match raw_png {
        Some(bytes) => bytes,
        None => png(decoded)?,
    };
    ensure!(
        bytes.len() <= PORTABLE_PNG_LIMIT,
        "managed PNG exceeds the portable bundle budget"
    );
    Ok((bytes, pixels))
}

fn raster(bytes: &[u8]) -> Result<DynamicImage> {
    raster_with_budget(bytes, PIXEL_LIMIT)
}

fn raster_with_budget(bytes: &[u8], pixels: u64) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    ensure!(
        matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)),
        "use PNG or JPEG image bytes"
    );
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(pixels * 8);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .context("expected a supported raster image")?;
    let (width, height) = decoder.dimensions();
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= pixels,
        "image exceeds the decoded pixel limit"
    );
    let mut allocation = Limits::default();
    allocation.max_alloc = Some(pixels * 8);
    allocation.reserve(decoder.total_bytes())?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn png(image: DynamicImage) -> Result<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, ImageFormat::Png)?;
    let bytes = bytes.into_inner();
    ensure!(
        bytes.len() <= PORTABLE_PNG_LIMIT,
        "image exceeds the managed PNG size limit"
    );
    Ok(bytes)
}

fn decode_bytes(encoded: &str, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        encoded.len() <= limit.div_ceil(3) * 4,
        "image exceeds the encoded byte limit"
    );
    let bytes = STANDARD
        .decode(encoded)
        .context("image bytes are not valid base64")?;
    ensure!(bytes.len() <= limit, "image exceeds the byte limit");
    Ok(bytes)
}

fn asset_id(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut id = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

pub(crate) fn persist_bundle_assets(
    root: &Path,
    assets: Vec<(&str, Vec<u8>)>,
) -> Result<HashMap<String, String>> {
    assets
        .into_iter()
        .map(|(id, bytes)| Ok((id.to_owned(), persist(root, id, &bytes)?)))
        .collect()
}

fn persist(root: &Path, id: &str, bytes: &[u8]) -> Result<String> {
    fs::create_dir_all(root)?;
    let root = root.canonicalize()?;
    let path = root.join(format!("{id}.png"));
    let written = if !path.exists() {
        let mut temp = tempfile::NamedTempFile::new_in(&root)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => true,
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        }
    } else {
        false
    };
    ensure!(
        written
            || (fs::symlink_metadata(&path)?.file_type().is_file()
                && read_limited(File::open(&path)?, PORTABLE_PNG_LIMIT)? == bytes),
        "existing managed image does not match its expected bytes"
    );
    File::open(&root)?.sync_all()?;
    File::open(
        root.parent()
            .context("managed image directory has no parent")?,
    )?
    .sync_all()?;
    Ok(path
        .to_str()
        .context("managed image path is not UTF-8")?
        .to_owned())
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ImportAsset {
    pub(crate) document: String,
    pub(crate) board: String,
    pub(crate) revision: String,
    pub(crate) key: String,
    pub(crate) at: [f32; 2],
    pub(crate) bytes: String,
}

#[derive(Clone, Copy)]
pub(crate) struct AssetPlan<'a> {
    at: [f32; 2],
    bytes: &'a str,
}

impl ImportAsset {
    pub(crate) fn encode(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    pub(crate) fn prepare(&self) -> Result<GuardedApply<'_>, &'static str> {
        let document = parse_id(&self.document, "doc_").ok_or("provide a document ID")?;
        let board = parse_id(&self.board, "blk_").ok_or("provide a Whiteboard Block ID")?;
        let revision = parse_revision(&self.revision, document)
            .ok_or("use a revision from Whiteboard overview")?;
        if self.key.trim().is_empty()
            || self.key.len() > 128
            || !self
                .at
                .into_iter()
                .all(|x| x.is_finite() && x.abs() <= 1_000_000.)
            || self.bytes.len() > ASSET_LIMIT.div_ceil(3) * 4
        {
            return Err(
                "provide bounded coordinates, image bytes and an idempotency key of 1–128 bytes",
            );
        }
        let mut hash = Sha256::new();
        hash.update(b"import_asset\0");
        for x in self.at {
            hash.update(x.to_le_bytes());
        }
        hash.update(self.bytes.as_bytes());
        Ok(GuardedApply {
            document,
            board,
            revision,
            key: Some(&self.key),
            digest: hash.finalize().into(),
            scope: None,
            plan: BoardPlan::Asset(AssetPlan {
                at: self.at,
                bytes: &self.bytes,
            }),
        })
    }
}

impl AssetPlan<'_> {
    pub(crate) fn apply(self, scene: &mut Scene, root: &Path) -> Result<AppliedPatch> {
        let raw = decode_bytes(self.bytes, ASSET_LIMIT)?;
        let image = raster(&raw)?;
        let (width, height) = (image.width() as f32, image.height() as f32);
        let scale = (512. / width.max(height)).min(1.);
        let [x, y] = self.at;
        ensure!(
            x + width * scale <= 1_000_000. && y + height * scale <= 1_000_000.,
            "placed image exceeds supported world coordinates"
        );
        let bytes = png(image)?;
        let src = persist(root, &asset_id(&bytes), &bytes)?;
        let id = scene.next_element_id.max(
            scene
                .elements
                .iter()
                .map(|element| element.id.saturating_add(1))
                .max()
                .unwrap_or(0),
        );
        scene.next_element_id = id
            .checked_add(1)
            .context("Whiteboard element IDs are exhausted")?;
        scene.elements.push(Element {
            id,
            kind: ElementKind::Image(ImageGeom {
                src,
                x,
                y,
                w: width * scale,
                h: height * scale,
                rotation: 0.,
            }),
            stroke: None,
            fill: None,
            label: None,
            label_color: None,
            styles: Vec::new(),
            mindmap: None,
        });
        Ok(AppliedPatch {
            references: BTreeMap::from([("image".into(), format!("el_{id}"))]),
            placements: Vec::new(),
            order_subjects: Vec::new(),
        })
    }
}
