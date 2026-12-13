use log::debug;
use rapidhash::fast::RapidHasher;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;
use std::{fs, path::PathBuf};

pub(crate) mod css;
mod image;
pub mod image_cache;
pub mod prefetch;
pub(crate) mod sanitize_filename;
mod script;
mod style;
mod tailwind;
pub use image::{Image, ImageFormat, ImageOptions, ImagePlaceholder, RenderWithAlt, RenderedImage};
pub use prefetch::PrefetchPlugin;
pub use script::Script;
pub use style::{Style, StyleOptions};
pub use tailwind::run_tailwind;

use crate::assets::image_cache::ImageCache;
use crate::errors::AssetError;
use crate::{AssetHashingStrategy, BuildOptions};

/// Cache key for asset hash computation, capturing the file path and
/// all options that affect the hash output.
#[derive(Hash, PartialEq, Eq, Clone)]
pub struct AssetHashKey {
    path: PathBuf,
    options_hash: u64,
}

impl AssetHashKey {
    fn new(path: &Path, config: Option<&HashConfig>, hash_length: usize) -> Self {
        let mut hasher = RapidHasher::default();
        hash_length.hash(&mut hasher);
        if let Some(cfg) = config {
            std::mem::discriminant(&cfg.asset_type).hash(&mut hasher);
            std::mem::discriminant(cfg.hashing_strategy).hash(&mut hasher);
            match &cfg.asset_type {
                HashAssetType::Image(opts) => opts.hash(&mut hasher),
                HashAssetType::Style(opts) => opts.hash(&mut hasher),
                HashAssetType::Script => {}
            }
        }
        let options_hash = hasher.finish();
        Self {
            path: path.to_path_buf(),
            options_hash,
        }
    }

    /// Reconstruct a key from raw persisted values.
    pub(crate) fn from_raw(path: PathBuf, options_hash: u64) -> Self {
        Self { path, options_hash }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn options_hash(&self) -> u64 {
        self.options_hash
    }
}

/// Shared cache for asset hash computations, avoiding redundant file reads
/// when multiple pages add the same asset (e.g. a shared layout CSS file).
pub type AssetHashCache = Rc<RefCell<FxHashMap<AssetHashKey, String>>>;

#[derive(Default)]
pub struct RouteAssets {
    pub images: FxHashSet<Image>,
    pub scripts: FxHashSet<Script>,
    pub styles: FxHashSet<Style>,

    pub(crate) options: RouteAssetsOptions,
    pub(crate) image_cache: Option<ImageCache>,
    pub(crate) hash_cache: Option<AssetHashCache>,
}

#[derive(Clone)]
pub struct RouteAssetsOptions {
    pub assets_dir: PathBuf,
    pub output_assets_dir: PathBuf,
    pub hashing_strategy: AssetHashingStrategy,
    pub hash_length: usize,
    /// Must match what `url_to_disk_path` produces for the placeholder URL.
    pub(crate) output_dir: PathBuf,
    pub(crate) intermediate_url_format: IntermediateUrlFormat,
}

/// URL format for bundled assets pre-substitution. Coronate sets `Placeholder`;
/// library-mode pipelines see `SourceHash`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum IntermediateUrlFormat {
    /// Source-hash URL matching `build_path`. Library mode treats this as final.
    #[default]
    SourceHash,
    /// Sentinel URL coronate rewrites post-bundle to the content-hashed name.
    Placeholder,
}

pub(crate) const PENDING_URL_PREFIX: &str = "/__maudit_pending__/";

impl Default for RouteAssetsOptions {
    fn default() -> Self {
        let default_build_options = BuildOptions::default();
        let page_assets_options = default_build_options.route_assets_options();

        Self {
            assets_dir: default_build_options.assets.assets_dir,
            output_assets_dir: page_assets_options.assets_dir,
            hashing_strategy: page_assets_options.hashing_strategy,
            hash_length: page_assets_options.hash_length,
            output_dir: default_build_options.output_dir,
            intermediate_url_format: IntermediateUrlFormat::default(),
        }
    }
}

impl RouteAssets {
    pub fn new(
        assets_options: &RouteAssetsOptions,
        image_cache: Option<ImageCache>,
        hash_cache: Option<AssetHashCache>,
    ) -> Self {
        Self {
            options: assets_options.clone(),
            image_cache,
            hash_cache,
            images: FxHashSet::default(),
            scripts: FxHashSet::default(),
            styles: FxHashSet::default(),
        }
    }

    pub fn with_default_assets(
        assets_options: &RouteAssetsOptions,
        image_cache: Option<ImageCache>,
        hash_cache: Option<AssetHashCache>,
        scripts: Vec<Script>,
        styles: Vec<Style>,
    ) -> Self {
        let mut route_assets = Self::new(assets_options, image_cache, hash_cache);

        for script in scripts {
            route_assets.scripts.insert(script);
        }

        for style in styles {
            route_assets.styles.insert(style);
        }

        route_assets
    }

    /// Compute or look up a cached asset hash.
    fn cached_hash(&self, path: &Path, config: Option<&HashConfig>) -> Result<String, AssetError> {
        let key = AssetHashKey::new(path, config, self.options.hash_length);

        if let Some(cache) = &self.hash_cache
            && let Some(hash) = cache.borrow().get(&key)
        {
            return Ok(hash.clone());
        }

        let hash = calculate_hash(path, config, self.options.hash_length)?;

        if let Some(cache) = &self.hash_cache {
            cache.borrow_mut().insert(key, hash.clone());
        }

        Ok(hash)
    }

    pub fn assets(&self) -> impl Iterator<Item = &dyn Asset> {
        self.images
            .iter()
            .map(|asset| asset as &dyn Asset)
            .chain(self.scripts.iter().map(|asset| asset as &dyn Asset))
            .chain(self.styles.iter().map(|asset| asset as &dyn Asset))
    }

    /// Get all styles that are marked as included
    pub fn included_styles(&self) -> impl Iterator<Item = &Style> {
        self.styles.iter().filter(|s| s.included)
    }

    /// Get all scripts that are marked as included
    pub fn included_scripts(&self) -> impl Iterator<Item = &Script> {
        self.scripts.iter().filter(|s| s.included)
    }

    /// Add an image to the page assets, causing the file to be created in the output directory. The image is resolved relative to the current working directory.
    ///
    /// The image will not automatically be included in the page, but can be included through the `.url()` method on the returned `Image` object.
    pub fn add_image_with_options<P>(
        &mut self,
        image_path: P,
        options: ImageOptions,
    ) -> Result<Image, AssetError>
    where
        P: Into<PathBuf>,
    {
        let image_path = image_path.into();
        let image_path =
            fs::canonicalize(&image_path).map_err(|e| AssetError::CanonicalizeFailed {
                path: image_path.clone(),
                source: e,
            })?;

        let image_options = if options == ImageOptions::default() {
            None
        } else {
            Some(options)
        };

        let hash = self.cached_hash(
            &image_path,
            Some(&HashConfig {
                asset_type: HashAssetType::Image(
                    image_options.as_ref().unwrap_or(&ImageOptions::default()),
                ),
                hashing_strategy: &self.options.hashing_strategy,
            }),
        )?;

        let image = Image::new(
            image_path,
            image_options,
            hash,
            &self.options,
            self.image_cache.clone(),
        );

        self.images.insert(image.clone());

        Ok(image)
    }

    pub fn add_image<P>(&mut self, image_path: P) -> Result<Image, AssetError>
    where
        P: Into<PathBuf>,
    {
        self.add_image_with_options(image_path, ImageOptions::default())
    }

    /// Add an image to the page assets, panicking on error. See [RouteAssets::add_image_with_options] for details.
    pub fn add_image_with_options_unchecked<P>(
        &mut self,
        image_path: P,
        options: ImageOptions,
    ) -> Image
    where
        P: Into<PathBuf>,
    {
        self.add_image_with_options(image_path, options)
            .expect("Failed to add image")
    }

    /// Add an image to the page assets, panicking on error. See [RouteAssets::add_image] for details.
    pub fn add_image_unchecked<P>(&mut self, image_path: P) -> Image
    where
        P: Into<PathBuf>,
    {
        self.add_image(image_path).expect("Failed to add image")
    }

    /// Add a script to the page assets, causing the file to be created in the output directory. The script is resolved relative to the current working directory.
    ///
    /// The script will not automatically be included in the page, but can be included through the `.url()` method on the returned `Script` object.
    /// Alternatively, a script can be included automatically using the [RouteAssets::include_script] method instead.
    pub fn add_script<P>(&mut self, script_path: P) -> Result<Script, AssetError>
    where
        P: Into<PathBuf>,
    {
        let script_path = script_path.into();
        let script_path =
            fs::canonicalize(&script_path).map_err(|e| AssetError::CanonicalizeFailed {
                path: script_path.clone(),
                source: e,
            })?;

        let hash = self.cached_hash(
            &script_path,
            Some(&HashConfig {
                asset_type: HashAssetType::Script,
                hashing_strategy: &self.options.hashing_strategy,
            }),
        )?;

        let script = Script::new(script_path, false, hash, &self.options);

        self.scripts.insert(script.clone());

        Ok(script)
    }

    /// Add a script to the page assets, panicking on error. See [RouteAssets::add_script] for details.
    pub fn add_script_unchecked<P>(&mut self, script_path: P) -> Script
    where
        P: Into<PathBuf>,
    {
        self.add_script(script_path).expect("Failed to add script")
    }

    /// Include a script in the page. The script is resolved relative to the current working directory.
    ///
    /// This method will automatically include the script in the `<head>` of the page, if it exists. If the page does not include a `<head>` tag, at this time this method will silently fail.
    ///
    /// Subsequent calls to this function using the same path will result in the same script being included multiple times.
    pub fn include_script<P>(&mut self, script_path: P) -> Result<(), AssetError>
    where
        P: Into<PathBuf>,
    {
        let script_path = script_path.into();
        let script_path =
            fs::canonicalize(&script_path).map_err(|e| AssetError::CanonicalizeFailed {
                path: script_path.clone(),
                source: e,
            })?;

        let hash = self.cached_hash(
            &script_path,
            Some(&HashConfig {
                asset_type: HashAssetType::Script,
                hashing_strategy: &self.options.hashing_strategy,
            }),
        )?;

        let script = Script::new(script_path, true, hash, &self.options);

        self.scripts.insert(script);

        Ok(())
    }

    /// Include a script in the page, panicking on error. See [RouteAssets::include_script] for details.
    pub fn include_script_unchecked<P>(&mut self, script_path: P)
    where
        P: Into<PathBuf>,
    {
        self.include_script(script_path)
            .expect("Failed to include script")
    }

    /// Add a style to the page assets, causing the file to be created in the output directory. The style is resolved relative to the current working directory.
    ///
    /// The style will not automatically be included in the page, but can be included through the `.url()` method on the returned `Style` object.
    /// Alternatively, a style can be included automatically using the [RouteAssets::include_style] method instead.
    ///
    /// Subsequent calls to this method using the same path will return the same style, as such, the value returned by this method can be cloned and used multiple times without issue. This method is equivalent to calling `add_style_with_options` with the default `StyleOptions` and is purely provided for convenience.
    pub fn add_style<P>(&mut self, style_path: P) -> Result<Style, AssetError>
    where
        P: Into<PathBuf>,
    {
        self.add_style_with_options(style_path, StyleOptions::default())
    }

    /// Add a style to the page assets, panicking on error. See [RouteAssets::add_style] for details.
    pub fn add_style_unchecked<P>(&mut self, style_path: P) -> Style
    where
        P: Into<PathBuf>,
    {
        self.add_style(style_path).expect("Failed to add style")
    }

    /// Add a style to the page assets, causing the file to be created in the output directory. The style is resolved relative to the current working directory.
    ///
    /// The style will not automatically be included in the page, but can be included through the `.url()` method on the returned `Style` object.
    ///
    /// Subsequent calls to this method using the same path will return the same style, as such, the value returned by this method can be cloned and used multiple times without issue.
    pub fn add_style_with_options<P>(
        &mut self,
        style_path: P,
        options: StyleOptions,
    ) -> Result<Style, AssetError>
    where
        P: Into<PathBuf>,
    {
        let style_path = style_path.into();
        let style_path =
            fs::canonicalize(&style_path).map_err(|e| AssetError::CanonicalizeFailed {
                path: style_path.clone(),
                source: e,
            })?;

        let hash = self.cached_hash(
            &style_path,
            Some(&HashConfig {
                asset_type: HashAssetType::Style(&options),
                hashing_strategy: &self.options.hashing_strategy,
            }),
        )?;

        let style = Style::new(style_path, false, &options, hash, &self.options);

        self.styles.insert(style.clone());

        Ok(style)
    }

    /// Add a style with options to the page assets, panicking on error. See [RouteAssets::add_style_with_options] for details.
    pub fn add_style_with_options_unchecked<P>(
        &mut self,
        style_path: P,
        options: StyleOptions,
    ) -> Style
    where
        P: Into<PathBuf>,
    {
        self.add_style_with_options(style_path, options)
            .expect("Failed to add style")
    }

    /// Include a style in the page
    ///
    /// This method will automatically include the style in the `<head>` of the page, if it exists. If the page does not include a `<head>` tag, at this time this method will silently fail.
    ///
    /// Subsequent calls to this method using the same path will result in the same style being included multiple times. This method is equivalent to calling `include_style_with_options` with the default `StyleOptions` and is purely provided for convenience.
    pub fn include_style<P>(&mut self, style_path: P) -> Result<(), AssetError>
    where
        P: Into<PathBuf>,
    {
        self.include_style_with_options(style_path, StyleOptions::default())
    }

    /// Include a style in the page, panicking on error. See [RouteAssets::include_style] for details.
    pub fn include_style_unchecked<P>(&mut self, style_path: P)
    where
        P: Into<PathBuf>,
    {
        self.include_style(style_path)
            .expect("Failed to include style")
    }

    /// Include a style in the page
    ///
    /// This method will automatically include the style in the `<head>` of the page, if it exists. If the page does not include a `<head>` tag, at this time this method will silently fail.
    ///
    /// Subsequent calls to this method using the same path will result in the same style being included multiple times.
    pub fn include_style_with_options<P>(
        &mut self,
        style_path: P,
        options: StyleOptions,
    ) -> Result<(), AssetError>
    where
        P: Into<PathBuf>,
    {
        let style_path = style_path.into();
        let style_path =
            fs::canonicalize(&style_path).map_err(|e| AssetError::CanonicalizeFailed {
                path: style_path.clone(),
                source: e,
            })?;

        let hash = self.cached_hash(
            &style_path,
            Some(&HashConfig {
                asset_type: HashAssetType::Style(&options),
                hashing_strategy: &self.options.hashing_strategy,
            }),
        )?;

        let style = Style::new(style_path, true, &options, hash, &self.options);

        self.styles.insert(style);

        Ok(())
    }

    /// Include a style with options in the page, panicking on error. See [RouteAssets::include_style_with_options] for details.
    pub fn include_style_with_options_unchecked<P>(&mut self, style_path: P, options: StyleOptions)
    where
        P: Into<PathBuf>,
    {
        self.include_style_with_options(style_path, options)
            .expect("Failed to include style")
    }
}

pub trait Asset: Sync + Send {
    fn build_path(&self) -> &Path;
    fn url(&self) -> &str;
    fn path(&self) -> &PathBuf;
    fn filename(&self) -> &PathBuf;
}

macro_rules! implement_asset_trait {
    ($type:ty) => {
        impl Asset for $type {
            fn path(&self) -> &PathBuf {
                &self.path
            }

            fn filename(&self) -> &PathBuf {
                &self.filename
            }

            fn build_path(&self) -> &Path {
                &self.build_path
            }

            fn url(&self) -> &str {
                &self.url
            }
        }
    };
}

implement_asset_trait!(Image);
implement_asset_trait!(Script);
implement_asset_trait!(Style);

pub struct HashConfig<'a> {
    pub asset_type: HashAssetType<'a>,
    pub hashing_strategy: &'a AssetHashingStrategy,
}

pub enum HashAssetType<'a> {
    Image(&'a ImageOptions),
    Style(&'a StyleOptions),
    Script,
}

fn make_filename(path: &Path, hash: &String, extension: Option<&str>) -> PathBuf {
    let file_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("asset");

    let sanitized_stem = sanitize_filename::default_sanitize_file_name(file_stem);

    let mut filename = PathBuf::new();
    filename.push(format!("{}.{}", sanitized_stem, hash));

    if let Some(extension) = extension {
        filename.set_extension(format!("{}.{}", hash, extension));
    }

    filename
}

/// Joins `Normal` path components with `/`. Avoids `Path::display()`, which
/// would emit `\` on Windows.
pub(crate) fn path_to_url_segment(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn make_final_url(assets_dir: &Path, file_name: &Path) -> String {
    format!(
        "/{}/{}",
        path_to_url_segment(assets_dir),
        path_to_url_segment(file_name)
    )
}

fn make_pending_url(file_name: &Path) -> String {
    format!("{}{}", PENDING_URL_PREFIX, path_to_url_segment(file_name))
}

/// On-disk sibling of [`make_pending_url`]; substitution-map keys depend on this match.
fn make_pending_path(output_dir: &Path, file_name: &Path) -> PathBuf {
    output_dir.join(PENDING_URL_PREFIX.trim_start_matches('/')).join(file_name)
}

fn make_final_path(output_assets_dir: &Path, file_name: &Path) -> PathBuf {
    output_assets_dir.join(file_name)
}

pub fn calculate_hash(
    path: &Path,
    options: Option<&HashConfig>,
    hash_length: usize,
) -> Result<String, AssetError> {
    let start_time = Instant::now();
    let content = if options
        .is_some_and(|cfg| *cfg.hashing_strategy == AssetHashingStrategy::FastImprecise)
    {
        let metadata = fs::metadata(path).map_err(|e| AssetError::MetadataFailed {
            path: path.to_path_buf(),
            source: e,
        })?;

        let mut buf = Vec::with_capacity(16);
        buf.extend_from_slice(
            &metadata
                .modified()
                .map_err(|e| AssetError::MetadataFailed {
                    path: path.to_path_buf(),
                    source: e,
                })?
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| AssetError::MetadataFailed {
                    path: path.to_path_buf(),
                    source: std::io::Error::other(e),
                })?
                .as_secs()
                .to_le_bytes(),
        );

        buf.extend_from_slice(&metadata.len().to_le_bytes());

        buf
    } else {
        fs::read(path).map_err(|e| AssetError::ReadFailed {
            path: path.to_path_buf(),
            source: e,
        })?
    };

    // Pre-allocate a single buffer to hash at once
    let mut buf = Vec::with_capacity(content.len() + 256);
    buf.extend_from_slice(&content);
    buf.extend_from_slice(path.to_string_lossy().as_bytes());

    if let Some(options) = options {
        match options.asset_type {
            // Tag each option so `width: 100` and `height: 100` don't hash the same bytes.
            HashAssetType::Image(opts) => {
                if let Some(width) = opts.width {
                    buf.push(b'w');
                    buf.extend_from_slice(&width.to_le_bytes());
                }
                if let Some(height) = opts.height {
                    buf.push(b'h');
                    buf.extend_from_slice(&height.to_le_bytes());
                }
                if let Some(format) = &opts.format {
                    buf.push(b'f');
                    buf.extend_from_slice(&format.to_hash_value().to_le_bytes());
                }
            }
            HashAssetType::Style(opts) => {
                buf.push(opts.tailwind as u8);
            }
            HashAssetType::Script => { /* No extra options for scripts yet */ }
        }
    }

    let mut hasher = RapidHasher::default();
    hasher.write(&buf);
    let hash = hasher.finish(); // one-shot, much faster than streaming

    debug!(
        "Calculated hash for asset {:?} in {:?}",
        path,
        start_time.elapsed()
    );

    // TODO: This works, but perhaps we can generate prettier hashes, see https://github.com/rolldown/rolldown/blob/abf62c45d7a69b42dab4bff92095e320b418e9b8/crates/rolldown_utils/src/xxhash.rs
    Ok(format_asset_hash(hash, hash_length))
}

pub(crate) const DEFAULT_HASH_LENGTH: usize = 8;

pub(crate) fn format_asset_hash(hash: u64, hash_length: usize) -> String {
    let hex = format!("{:016x}", hash);
    hex[..hash_length.clamp(1, hex.len())].to_string()
}

pub(crate) fn check_image_filename_collisions<'a>(
    images: impl IntoIterator<Item = (&'a Path, &'a Path)>,
) -> Result<(), AssetError> {
    let mut source_by_filename: FxHashMap<&Path, &Path> = FxHashMap::default();
    for (source, filename) in images {
        let first_source = *source_by_filename.entry(filename).or_insert(source);
        if first_source != source {
            return Err(AssetError::ImageFilenameCollision {
                filename: filename.to_path_buf(),
                first: first_source.to_path_buf(),
                second: source.to_path_buf(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::{
        AssetHashingStrategy,
        assets::{
            Asset, AssetHashCache, ImageFormat, ImageOptions, RouteAssets, RouteAssetsOptions,
            StyleOptions, check_image_filename_collisions, make_filename,
        },
        errors::AssetError,
    };

    fn setup_temp_dir() -> tempfile::TempDir {
        let temp_dir = tempfile::tempdir().unwrap();

        std::fs::write(
            temp_dir.path().join("style.css"),
            "body { background: red; }",
        )
        .unwrap();
        std::fs::write(
            temp_dir.path().join("script.js"),
            "console.log('Hello, world!');",
        )
        .unwrap();
        std::fs::write(temp_dir.path().join("image.png"), b"").unwrap();
        temp_dir
    }

    #[test]
    fn test_add_style() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();
        page_assets
            .add_style(temp_dir.path().join("style.css"))
            .unwrap();

        assert!(page_assets.styles.len() == 1);
    }

    #[test]
    fn test_include_style() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        page_assets
            .include_style(temp_dir.path().join("style.css"))
            .unwrap();

        assert!(page_assets.styles.len() == 1);
        assert!(page_assets.included_styles().count() == 1);
    }

    #[test]
    fn test_add_script() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        page_assets
            .add_script(temp_dir.path().join("script.js"))
            .unwrap();
        assert!(page_assets.scripts.len() == 1);
    }

    #[test]
    fn test_include_script() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        page_assets
            .include_script(temp_dir.path().join("script.js"))
            .unwrap();

        assert!(page_assets.scripts.len() == 1);
        assert!(page_assets.included_scripts().count() == 1);
    }

    #[test]
    fn test_add_image() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        page_assets
            .add_image(temp_dir.path().join("image.png"))
            .unwrap();
        assert!(page_assets.images.len() == 1);
    }

    #[test]
    fn test_asset_has_leading_slash() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        let image = page_assets
            .add_image(temp_dir.path().join("image.png"))
            .unwrap();
        assert_eq!(image.url().chars().next(), Some('/'));

        let script = page_assets
            .add_script(temp_dir.path().join("script.js"))
            .unwrap();
        assert_eq!(script.url().chars().next(), Some('/'));

        let style = page_assets
            .add_style(temp_dir.path().join("style.css"))
            .unwrap();
        assert_eq!(style.url().chars().next(), Some('/'));
    }

    #[test]
    fn test_asset_url_include_hash() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        let image = page_assets
            .add_image(temp_dir.path().join("image.png"))
            .unwrap();
        assert!(image.url().contains(&image.hash));

        let script = page_assets
            .add_script(temp_dir.path().join("script.js"))
            .unwrap();
        assert!(script.url().contains(&script.hash));

        let style = page_assets
            .add_style(temp_dir.path().join("style.css"))
            .unwrap();
        assert!(style.url().contains(&style.hash));
    }

    #[test]
    fn test_asset_path_include_hash() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        let image = page_assets
            .add_image(temp_dir.path().join("image.png"))
            .unwrap();
        assert!(
            image
                .build_path()
                .to_string_lossy()
                .contains(&image.hash)
        );

        let script = page_assets
            .add_script(temp_dir.path().join("script.js"))
            .unwrap();
        assert!(
            script
                .build_path()
                .to_string_lossy()
                .contains(&script.hash)
        );

        let style = page_assets
            .add_style(temp_dir.path().join("style.css"))
            .unwrap();
        assert!(
            style
                .build_path()
                .to_string_lossy()
                .contains(&style.hash)
        );
    }

    #[test]
    fn test_image_hash_different_options() {
        let temp_dir = setup_temp_dir();
        let image_path = temp_dir.path().join("image.png");

        let img = image::ImageBuffer::<image::Rgba<u8>, _>::from_fn(1, 1, |_x, _y| {
            image::Rgba([255, 0, 0, 255])
        });
        img.save(&image_path).unwrap();

        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hashing_strategy: AssetHashingStrategy::Precise,
                ..Default::default()
            },
            None,
            None,
        );

        // Test that different options produce different hashes
        let image_default = page_assets.add_image(&image_path).unwrap();
        let image_webp = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    format: Some(ImageFormat::WebP),
                    ..Default::default()
                },
            )
            .unwrap();
        let image_resized = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    width: Some(100),
                    height: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();
        let image_combined = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    width: Some(100),
                    height: Some(100),
                    format: Some(ImageFormat::WebP),
                },
            )
            .unwrap();

        // All hashes should be different
        let hashes = [
            &image_default.hash,
            &image_webp.hash,
            &image_resized.hash,
            &image_combined.hash,
        ];

        for (i, hash1) in hashes.iter().enumerate() {
            for (j, hash2) in hashes.iter().enumerate() {
                if i != j {
                    assert_ne!(
                        hash1, hash2,
                        "Hashes should be different for different options"
                    );
                }
            }
        }
    }

    #[test]
    fn test_image_hash_same_options() {
        let temp_dir = setup_temp_dir();
        let image_path = temp_dir.path().join("image.png");

        // Create a simple test PNG (1x1 transparent pixel)
        let png_data = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&image_path, png_data).unwrap();

        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hashing_strategy: AssetHashingStrategy::Precise,
                ..Default::default()
            },
            None,
            None,
        );

        // Same options should produce same hash
        let image1 = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    width: Some(200),
                    height: Some(150),
                    format: Some(ImageFormat::Jpeg),
                },
            )
            .unwrap();

        let image2 = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    width: Some(200),
                    height: Some(150),
                    format: Some(ImageFormat::Jpeg),
                },
            )
            .unwrap();

        assert_eq!(
            image1.hash, image2.hash,
            "Same options should produce same hash"
        );
    }

    #[test]
    fn test_image_hash_width_differs_from_height() {
        let temp_dir = setup_temp_dir();
        let image_path = temp_dir.path().join("image.png");

        let img = image::ImageBuffer::<image::Rgba<u8>, _>::from_fn(1, 1, |_x, _y| {
            image::Rgba([255, 0, 0, 255])
        });
        img.save(&image_path).unwrap();

        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hashing_strategy: AssetHashingStrategy::Precise,
                ..Default::default()
            },
            None,
            None,
        );

        let image_width = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    width: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();
        let image_height = page_assets
            .add_image_with_options(
                &image_path,
                ImageOptions {
                    height: Some(100),
                    ..Default::default()
                },
            )
            .unwrap();

        assert_ne!(image_width.hash, image_height.hash);
    }

    #[test]
    fn test_image_filename_collision_between_different_sources() {
        let result = check_image_filename_collisions([
            (Path::new("/a/cover.png"), Path::new("cover.1234abcd.avif")),
            (Path::new("/b/cover.png"), Path::new("cover.1234abcd.avif")),
        ]);

        assert!(matches!(
            result,
            Err(AssetError::ImageFilenameCollision { .. })
        ));
    }

    #[test]
    fn test_image_filename_shared_by_same_source() {
        let result = check_image_filename_collisions([
            (Path::new("/a/cover.png"), Path::new("cover.1234abcd.avif")),
            (Path::new("/a/cover.png"), Path::new("cover.1234abcd.avif")),
            (Path::new("/b/cover.png"), Path::new("cover.5678ef90.avif")),
        ]);

        assert!(result.is_ok());
    }

    fn script_hash_with_length(
        hash_length: usize,
        hash_cache: Option<AssetHashCache>,
        script_path: &Path,
    ) -> String {
        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hash_length,
                ..Default::default()
            },
            None,
            hash_cache,
        );
        let script = page_assets.add_script(script_path).unwrap();
        assert!(script.url().contains(&script.hash));
        script.hash
    }

    #[test]
    fn test_hash_length_defaults_to_eight() {
        let temp_dir = setup_temp_dir();
        let mut page_assets = RouteAssets::default();

        let script = page_assets
            .add_script(temp_dir.path().join("script.js"))
            .unwrap();

        assert_eq!(script.hash.len(), 8);
    }

    #[test]
    fn test_hash_length_is_configurable() {
        let temp_dir = setup_temp_dir();
        let script_path = temp_dir.path().join("script.js");

        assert_eq!(script_hash_with_length(12, None, &script_path).len(), 12);
    }

    #[test]
    fn test_hash_length_is_clamped() {
        let temp_dir = setup_temp_dir();
        let script_path = temp_dir.path().join("script.js");

        assert_eq!(script_hash_with_length(0, None, &script_path).len(), 1);
        assert_eq!(script_hash_with_length(64, None, &script_path).len(), 16);
    }

    #[test]
    fn test_hash_cache_respects_hash_length() {
        let temp_dir = setup_temp_dir();
        let script_path = temp_dir.path().join("script.js");
        let hash_cache = AssetHashCache::default();

        let short = script_hash_with_length(6, Some(hash_cache.clone()), &script_path);
        let long = script_hash_with_length(12, Some(hash_cache), &script_path);

        assert_eq!(short.len(), 6);
        assert_eq!(long.len(), 12);
        assert!(long.starts_with(&short));
    }

    #[test]
    fn test_style_hash_different_options() {
        let temp_dir = setup_temp_dir();
        let style_path = temp_dir.path().join("style.css");

        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hashing_strategy: AssetHashingStrategy::Precise,
                ..Default::default()
            },
            None,
            None,
        );

        // Test that different tailwind options produce different hashes
        let style_default = page_assets.add_style(&style_path).unwrap();
        let style_tailwind = page_assets
            .add_style_with_options(&style_path, StyleOptions { tailwind: true })
            .unwrap();

        assert_ne!(
            style_default.hash, style_tailwind.hash,
            "Different tailwind options should produce different hashes"
        );
    }

    #[test]
    fn test_hash_includes_path() {
        let temp_dir = setup_temp_dir();

        // Create two identical files with different paths
        let content = "body { background: blue; }";
        let style1_path = temp_dir.path().join("style1.css");
        let style2_path = temp_dir.path().join("style2.css");

        std::fs::write(&style1_path, content).unwrap();
        std::fs::write(&style2_path, content).unwrap();

        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hashing_strategy: AssetHashingStrategy::Precise,
                ..Default::default()
            },
            None,
            None,
        );

        let style1 = page_assets.add_style(&style1_path).unwrap();
        let style2 = page_assets.add_style(&style2_path).unwrap();

        assert_ne!(
            style1.hash, style2.hash,
            "Different paths should produce different hashes even with same content"
        );
    }

    #[test]
    fn test_hash_includes_content() {
        let temp_dir = setup_temp_dir();
        let style_path = temp_dir.path().join("dynamic_style.css");

        let mut page_assets = RouteAssets::new(
            &RouteAssetsOptions {
                hashing_strategy: AssetHashingStrategy::Precise,
                ..Default::default()
            },
            None,
            None,
        );

        // Write first content and get hash
        std::fs::write(&style_path, "body { background: red; }").unwrap();
        let style1 = page_assets.add_style(&style_path).unwrap();
        let hash1 = style1.hash;

        // Write different content and get new hash
        std::fs::write(&style_path, "body { background: green; }").unwrap();
        let style2 = page_assets.add_style(&style_path).unwrap();
        let hash2 = style2.hash;

        assert_ne!(
            hash1, hash2,
            "Different content should produce different hashes"
        );
    }

    #[test]
    fn test_make_filename_normal_path() {
        let path = PathBuf::from("/foo/bar/test.png");
        let hash = "abc12".to_string();

        let filename = make_filename(&path, &hash, Some("png"));

        // Format is: stem.hash with extension hash.ext
        assert_eq!(filename.to_string_lossy(), "test.abc12.png");
    }

    #[test]
    fn test_make_filename_no_extension() {
        let path = PathBuf::from("/foo/bar/test");
        let hash = "abc12".to_string();

        let filename = make_filename(&path, &hash, None);

        assert_eq!(filename.to_string_lossy(), "test.abc12");
    }

    #[test]
    fn test_make_filename_fallback_for_root_path() {
        // Root path has no file stem
        let path = PathBuf::from("/");
        let hash = "abc12".to_string();

        let filename = make_filename(&path, &hash, Some("css"));

        // Should fallback to "asset"
        assert_eq!(filename.to_string_lossy(), "asset.abc12.css");
    }

    #[test]
    fn test_make_filename_fallback_for_dotdot_path() {
        // Path ending with ".." has no file stem
        let path = PathBuf::from("/foo/..");
        let hash = "xyz99".to_string();

        let filename = make_filename(&path, &hash, Some("js"));

        // Should fallback to "asset"
        assert_eq!(filename.to_string_lossy(), "asset.xyz99.js");
    }

    #[test]
    fn test_make_filename_with_special_characters() {
        // Test that special characters get sanitized
        let path = PathBuf::from("/foo/test:file*.txt");
        let hash = "def45".to_string();

        let filename = make_filename(&path, &hash, Some("txt"));

        // Special characters should be replaced with underscores
        let result = filename.to_string_lossy();
        assert!(result.contains("test_file_"));
        assert!(result.ends_with(".def45.txt"));
    }
}
