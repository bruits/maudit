use std::{env, path::PathBuf};

use crate::{
    assets::{DEFAULT_HASH_LENGTH, IntermediateUrlFormat, RouteAssetsOptions},
    is_dev,
    sitemap::SitemapOptions,
};

/// Derive the default cache directory.
///
/// Walks up from the current directory to find `Cargo.lock` (which lives at
/// the workspace/project root), then uses `<root>/target/maudit/<binary_name>`.
///
/// Falls back to `target/maudit/<binary_name>` if the root can't be found.
fn default_cache_dir() -> PathBuf {
    let binary_name = env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "unknown".to_string());

    let target_dir = env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| find_project_root().join("target"));

    target_dir.join("maudit").join(binary_name)
}

/// Find the project/workspace root by walking up from the current directory
/// looking for `Cargo.lock`.
fn find_project_root() -> PathBuf {
    let Ok(mut current) = env::current_dir() else {
        return PathBuf::from(".");
    };

    for _ in 0..5 {
        if current.join("Cargo.lock").exists() {
            return current;
        }
        if !current.pop() {
            break;
        }
    }

    PathBuf::from(".")
}

/// Maudit build options. Should be passed to [`coronate()`](crate::coronate()).
///
/// ## Examples
/// Default values:
/// ```rust
/// use maudit::{
///  content_sources, coronate, routes, BuildOptions, BuildOutput,
/// };
///
/// fn main() -> Result<BuildOutput, Box<dyn std::error::Error>> {
///   coronate(
///     routes![],
///     content_sources![],
///     BuildOptions::default(),
///   )
/// }
/// ```
/// Custom values:
/// ```rust
/// use maudit::{
///   content_sources, coronate, routes, BuildOptions, BuildOutput, AssetsOptions,
///   PrefetchOptions, PrefetchStrategy,
/// };
///
/// fn main() -> Result<BuildOutput, Box<dyn std::error::Error>> {
///   coronate(
///     routes![],
///     content_sources![],
///     BuildOptions {
///       output_dir: "public".into(),
///       static_dir: "static".into(),
///       assets: AssetsOptions {
///         assets_dir: "_assets".into(),
///         tailwind_binary_path: "./node_modules/.bin/tailwindcss".into(),
///         ..Default::default()
///       },
///       prefetch: PrefetchOptions {
///         strategy: PrefetchStrategy::Viewport,
///         ..Default::default()
///       },
///       ..Default::default()
///     },
///   )
/// }
/// ```
pub struct BuildOptions {
    /// Base URL for the site, e.g. `https://example.com` or `https://example.com/subdir`.
    /// This value is used to generate canonical URLs and can be used wherever the full site URL is needed (e.g. in SEO meta tags) through [`PageContext::base_url`](crate::route::PageContext::base_url) in pages.
    pub base_url: Option<String>,

    pub output_dir: PathBuf,
    pub static_dir: PathBuf,

    /// Whether to clean the output directory before building.
    ///
    /// When `incremental` is true, this is automatically overridden to false
    /// since incremental builds need to preserve previous output.
    pub clean_output_dir: bool,

    pub assets: AssetsOptions,

    pub prefetch: PrefetchOptions,

    /// Options for sitemap generation. See [`SitemapOptions`] for configuration.
    pub sitemap: SitemapOptions,

    /// Whether to use incremental builds. When enabled, only pages whose
    /// dependencies have changed will be re-rendered on subsequent builds.
    /// Defaults to `true`.
    pub incremental: bool,

    /// Directory for build cache storage.
    /// Defaults to `{workspace_root}/target/maudit/<binary_name>`.
    pub cache_dir: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PrefetchStrategy {
    /// No prefetching
    None,
    /// Prefetch links when users hover over them (with 80ms delay)
    Hover,
    /// Prefetch links when users click/tap on them
    Tap,
    /// Prefetch all links currently visible in the viewport
    Viewport,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PrerenderEagerness {
    /// Prerender as soon as possible
    Immediate,
    /// Prerender eagerly but not immediately
    Eager,
    /// Prerender with moderate eagerness
    Moderate,
    /// Prerender conservatively
    Conservative,
}

#[derive(Clone)]
pub struct PrefetchOptions {
    /// The prefetch strategy to use
    pub strategy: PrefetchStrategy,
    /// Enable prerendering using Speculation Rules API if supported.
    pub prerender: bool,
    /// Hint to the browser as to how eagerly it should prefetch/prerender.
    /// Only works when prerender is enabled and browser supports Speculation Rules API.
    pub eagerness: PrerenderEagerness,
}

impl Default for PrefetchOptions {
    fn default() -> Self {
        Self {
            strategy: PrefetchStrategy::Tap,
            prerender: false,
            eagerness: PrerenderEagerness::Immediate,
        }
    }
}

impl BuildOptions {
    /// Compute a hash of the options that affect rendered output.
    ///
    /// If this hash changes between builds, the entire cache is invalidated.
    pub(crate) fn options_hash(&self) -> String {
        use rapidhash::fast::RapidHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = RapidHasher::default();
        self.base_url.hash(&mut hasher);
        self.output_dir.hash(&mut hasher);
        std::mem::discriminant(&self.prefetch.strategy).hash(&mut hasher);
        self.prefetch.prerender.hash(&mut hasher);
        std::mem::discriminant(&self.prefetch.eagerness).hash(&mut hasher);
        std::mem::discriminant(&self.assets.hashing_strategy).hash(&mut hasher);
        self.assets.assets_dir.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    /// Returns the fully resolved assets options, with the `output_assets_dir` property resolved to be inside `output_dir`.
    /// e.g. if `output_dir` is `dist` and `assets.assets_dir` is `_maudit`, `output_assets_dir` will return `dist/_maudit`. The user-entered `assets.assets_dir` is also available and unchanged.
    pub fn route_assets_options(&self) -> RouteAssetsOptions {
        RouteAssetsOptions {
            assets_dir: self.assets.assets_dir.clone(),
            output_assets_dir: self.output_dir.join(&self.assets.assets_dir),
            hashing_strategy: self.assets.hashing_strategy,
            hash_length: self.assets.hash_length,
            output_dir: self.output_dir.clone(),
            intermediate_url_format: IntermediateUrlFormat::SourceHash,
        }
    }
}

#[derive(Clone)]
pub struct AssetsOptions {
    /// Path to [the TailwindCSS CLI binary](https://tailwindcss.com/docs/installation/tailwind-cli). By default `tailwindcss`, which assumes you've installed it globally (for example, through Homebrew) and that it is in your `PATH`.
    ///
    /// This is commonly set to `./node_modules/.bin/tailwindcss` or similar, in order to use a locally installed version.
    pub tailwind_binary_path: PathBuf,

    /// Directory inside the output directory to place built assets in.
    /// Defaults to `_maudit`.
    ///
    /// Note that this value is not automatically joined with the `output_dir` in `BuildOptions`. Use [`BuildOptions::route_assets_options()`] to get a `RouteAssetsOptions` with the correct final path.
    pub assets_dir: PathBuf,

    /// Strategy to use when hashing assets for fingerprinting.
    ///
    /// Defaults to [`AssetHashingStrategy::Precise`] in production builds, and [`AssetHashingStrategy::FastImprecise`] in development builds. Note that this means that the cache isn't shared between dev and prod builds by default, if you have a lot of assets you may want to set this to the same value in both environments.
    pub hashing_strategy: AssetHashingStrategy,

    /// Number of characters of an asset's hash to include in its filename, between 1 and 16. Values outside that range are clamped.
    /// Defaults to `8`.
    ///
    /// Two different assets with the same file name and extension only differ by their hash, so a site with many files sharing a name (for example, a `cover.png` in every content entry) may want to increase this to avoid collisions. Maudit will fail the build if two images would end up with the same filename.
    pub hash_length: usize,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum AssetHashingStrategy {
    /// Hash assets based on their full content, path and options (e.g. whether TailwindCSS is enabled for styles).
    Precise,
    /// Hash assets based on their modified time, size, path and options. This is much faster, but may lead to stale assets and sometimes unnecessary rebuilds.
    FastImprecise,
}

impl Default for AssetsOptions {
    fn default() -> Self {
        Self {
            tailwind_binary_path: "tailwindcss".into(),
            assets_dir: "_maudit".into(),
            hashing_strategy: if is_dev() {
                AssetHashingStrategy::FastImprecise
            } else {
                AssetHashingStrategy::Precise
            },
            hash_length: DEFAULT_HASH_LENGTH,
        }
    }
}

/// Provides default values for [`crate::coronate()`]. Designed to work for most projects.
///
/// ## Examples
/// ```rust
/// use maudit::{
///  content_sources, coronate, routes, BuildOptions, BuildOutput,
/// };
///
/// fn main() -> Result<BuildOutput, Box<dyn std::error::Error>> {
///   coronate(
///     routes![],
///     content_sources![],
///     BuildOptions::default(),
///   )
/// }
/// ```
impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            base_url: None,
            output_dir: "dist".into(),
            static_dir: "static".into(),
            clean_output_dir: true,
            prefetch: PrefetchOptions::default(),
            assets: AssetsOptions::default(),
            sitemap: SitemapOptions::default(),
            incremental: true,
            cache_dir: default_cache_dir(),
        }
    }
}
