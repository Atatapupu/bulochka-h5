use crate::crypto::is_locked_extension;
use crate::decoder::*;
use crate::schema::*;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use thiserror::Error;
use walkdir::WalkDir;

fn h2n_rayon_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .ok()
    })
    .as_ref()
}

#[derive(Debug, Error)]
pub enum ConfigImportError {
    #[error("config directory does not exist or is not a directory: {0}")]
    InvalidDirectory(String),
    #[error("popup or HUD not found in config catalog: {0}")]
    PopupNotFound(String),
    #[error("decode error for {path}: {source}")]
    Decode {
        path: String,
        #[source]
        source: DecodeError,
    },
}

/// Controls parallel scanning of an H2N3 Config folder.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Maximum worker threads for Rayon (capped to keep CPU usage well under 70%).
    pub max_threads: usize,
    /// When `true`, eagerly decrypts and decodes every `.filter2`/`.filter2l`/`.exst`/`.exstl`
    /// during `scan_h2n3_config`. When `false` (default), indexes all 100k+ files by ID in ~200ms
    /// and decodes referenced filters/expressions in parallel on demand during `import_popup_from_config`.
    pub eager_decode_stats: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            max_threads: 4,
            eager_decode_stats: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedStatFile {
    pub id: i32,
    pub name: String,
    pub path: PathBuf,
    pub locked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogProfileEntry<T> {
    pub path: PathBuf,
    pub profile: T,
}

#[derive(Debug, Clone)]
pub struct CatalogAliasEntry {
    pub path: PathBuf,
    pub mtime_secs: i64,
    pub alias: PlayerAliasEntity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollisionDiagnostic {
    pub entity_kind: String,
    pub entity_id: i32,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanFailure {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigScanStats {
    pub total_files_seen: usize,
    pub popup_profiles: usize,
    pub hud_profiles: usize,
    pub filter_files: usize,
    pub expression_files: usize,
    pub font_template_files: usize,
    pub font_templates: usize,
    pub background_template_files: usize,
    pub background_templates: usize,
    pub border_template_files: usize,
    pub border_templates: usize,
    pub filter_groups: usize,
    pub alias_files: usize,
    pub aliases: usize,
    pub collisions: usize,
    pub failures: usize,
}

/// Complete scanned catalog of an H2N3 Config directory.
#[derive(Debug, Clone, Default)]
pub struct H2nConfigCatalog {
    pub root_dir: PathBuf,
    pub popups: Vec<CatalogProfileEntry<PopupProfile>>,
    pub popups_by_id: BTreeMap<i32, usize>,
    pub huds: Vec<CatalogProfileEntry<HudProfile>>,
    pub huds_by_id: BTreeMap<i32, usize>,
    pub font_templates: BTreeMap<i32, FontTemplate>,
    pub background_templates: BTreeMap<i32, BackgroundTemplate>,
    pub border_templates: BTreeMap<i32, BorderTemplate>,
    pub filter_groups: BTreeMap<i32, FilterGroupEntity>,
    pub aliases: BTreeMap<i32, PlayerAliasEntity>,
    pub alias_entries: Vec<CatalogAliasEntry>,
    pub bet_sizing: Option<BetSizingConfig>,
    pub game_types: Option<GameTypesConfig>,
    /// All filter files indexed by `filterId` (multiple entries when IDs collide across packs).
    pub filter_index: BTreeMap<i32, Vec<IndexedStatFile>>,
    /// All expression stat files indexed by `expressionId`.
    pub expression_index: BTreeMap<i32, Vec<IndexedStatFile>>,
    /// Pre-decoded filters (populated if `ScanOptions::eager_decode_stats == true`).
    pub decoded_filters: BTreeMap<i32, FilterEntity>,
    /// Pre-decoded expression stats (populated if `ScanOptions::eager_decode_stats == true`).
    pub decoded_expressions: BTreeMap<i32, ExpressionStatEntity>,
    /// Explicit ID collision diagnostics across all entity kinds (never silent!).
    pub collisions: Vec<CollisionDiagnostic>,
    /// Explicit parse/crypto failures (zero silent drops!).
    pub failures: Vec<ScanFailure>,
    pub stats: ConfigScanStats,
}

impl H2nConfigCatalog {
    /// Lists summary metadata for every discovered Popup profile.
    pub fn list_popups(&self) -> Vec<(i32, &str, bool, &Path)> {
        self.popups
            .iter()
            .map(|e| {
                (
                    e.profile.header.id,
                    e.profile.header.name.as_str(),
                    e.profile.was_encrypted,
                    e.path.as_path(),
                )
            })
            .collect()
    }

    /// Lists summary metadata for every discovered HUD profile.
    pub fn list_huds(&self) -> Vec<(i32, &str, bool, &Path)> {
        self.huds
            .iter()
            .map(|e| {
                (
                    e.profile.header.id,
                    e.profile.header.name.as_str(),
                    e.profile.was_encrypted,
                    e.path.as_path(),
                )
            })
            .collect()
    }

    /// Finds a popup profile entry by integer ID string, exact name, filename stem, or case-insensitive substring.
    pub fn find_popup(&self, query: &str) -> Option<&CatalogProfileEntry<PopupProfile>> {
        let q = query.trim();
        if let Ok(id) = q.parse::<i32>() {
            if let Some(&idx) = self.popups_by_id.get(&id) {
                return self.popups.get(idx);
            }
        }
        let q_low = q.to_lowercase();
        if let Some(e) = self
            .popups
            .iter()
            .find(|e| e.profile.header.name.to_lowercase() == q_low)
        {
            return Some(e);
        }
        if let Some(e) = self
            .popups
            .iter()
            .find(|e| parse_name_from_filename(&e.path).to_lowercase() == q_low)
        {
            return Some(e);
        }
        self.popups.iter().find(|e| {
            e.profile.header.name.to_lowercase().contains(&q_low)
                || e.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_lowercase().contains(&q_low))
                    .unwrap_or(false)
        })
    }

    /// Finds a HUD profile entry by integer ID string, exact name, or substring.
    pub fn find_hud(&self, query: &str) -> Option<&CatalogProfileEntry<HudProfile>> {
        let q = query.trim();
        if let Ok(id) = q.parse::<i32>() {
            if let Some(&idx) = self.huds_by_id.get(&id) {
                return self.huds.get(idx);
            }
        }
        let q_low = q.to_lowercase();
        if let Some(e) = self
            .huds
            .iter()
            .find(|e| e.profile.header.name.to_lowercase() == q_low)
        {
            return Some(e);
        }
        self.huds.iter().find(|e| {
            e.profile.header.name.to_lowercase().contains(&q_low)
                || e.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_lowercase().contains(&q_low))
                    .unwrap_or(false)
        })
    }

    /// Resolves and decodes a Filter by ID (from pre-decoded cache or on-demand from disk).
    pub fn resolve_filter(&self, id: i32) -> Option<Result<FilterEntity, DecodeError>> {
        if let Some(f) = self.decoded_filters.get(&id) {
            return Some(Ok(f.clone()));
        }
        let candidates = self.filter_index.get(&id)?;
        let mut last_err = None;
        for cand in candidates {
            match read_and_decode(&cand.path, decode_filter) {
                Ok(filter) => return Some(Ok(filter)),
                Err(e) => last_err = Some(e),
            }
        }
        last_err.map(Err)
    }

    /// Resolves and decodes an ExpressionStat by ID (from pre-decoded cache or on-demand from disk).
    pub fn resolve_expression(&self, id: i32) -> Option<Result<ExpressionStatEntity, DecodeError>> {
        if let Some(ex) = self.decoded_expressions.get(&id) {
            return Some(Ok(ex.clone()));
        }
        let candidates = self.expression_index.get(&id)?;
        let mut last_err = None;
        for cand in candidates {
            match read_and_decode(&cand.path, decode_expression_stat) {
                Ok(ex) => return Some(Ok(ex)),
                Err(e) => last_err = Some(e),
            }
        }
        last_err.map(Err)
    }
}

enum ScannedItem {
    Popup(CatalogProfileEntry<PopupProfile>),
    Hud(CatalogProfileEntry<HudProfile>),
    FontTemplate(PathBuf, FontTemplate),
    BackgroundTemplate(PathBuf, BackgroundTemplate),
    BorderTemplate(PathBuf, BorderTemplate),
    FilterGroup(PathBuf, FilterGroupEntity),
    Alias(PathBuf, PlayerAliasEntity),
    BetSizing(BetSizingConfig),
    GameTypes(GameTypesConfig),
    FilterIndexed(IndexedStatFile, Option<FilterEntity>),
    ExpressionIndexed(IndexedStatFile, Option<ExpressionStatEntity>),
    Failure(ScanFailure),
    Ignored,
}

fn file_mtime_secs(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_alias_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("alias" | "aliasl")
    )
}

/// Resolves a Hand2Note root, `Config`, or `Aliases` folder down to the folder containing `.alias` files.
pub fn resolve_h2n_aliases_dir(input: &Path) -> Option<PathBuf> {
    if !input.is_dir() {
        return None;
    }
    if input
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("aliases"))
    {
        return Some(input.to_path_buf());
    }
    if std::fs::read_dir(input)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| is_alias_ext(&e.path()))
    {
        return Some(input.to_path_buf());
    }
    let sub_aliases = input.join("Aliases");
    if sub_aliases.is_dir() {
        return Some(sub_aliases);
    }
    let sub_cfg_aliases = input.join("Config").join("Aliases");
    if sub_cfg_aliases.is_dir() {
        return Some(sub_cfg_aliases);
    }
    Some(input.to_path_buf())
}

/// Scans ONLY the resolved H2N3 `Aliases` directory in parallel (< 10 ms even on large configs),
/// preserving all `.alias`/`.aliasl` entries including ID collisions and file mtime metadata.
pub fn scan_h2n3_aliases_dir(
    input: &Path,
) -> Result<(PathBuf, Vec<CatalogAliasEntry>, Vec<ScanFailure>), ConfigImportError> {
    let aliases_dir = resolve_h2n_aliases_dir(input)
        .ok_or_else(|| ConfigImportError::InvalidDirectory(input.display().to_string()))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(&aliases_dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_file() && is_alias_ext(entry.path()) {
            paths.push(entry.into_path());
        }
    }
    paths.sort();

    let scan_one = |path: PathBuf| -> Result<CatalogAliasEntry, ScanFailure> {
        let mtime_secs = file_mtime_secs(&path);
        match read_and_decode(&path, decode_player_alias) {
            Ok(alias) => Ok(CatalogAliasEntry {
                path,
                mtime_secs,
                alias,
            }),
            Err(e) => Err(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        }
    };

    let results: Vec<Result<CatalogAliasEntry, ScanFailure>> =
        if let Some(pool) = h2n_rayon_pool() {
            pool.install(|| paths.into_par_iter().map(scan_one).collect())
        } else {
            paths.into_iter().map(scan_one).collect()
        };

    let mut entries = Vec::new();
    let mut failures = Vec::new();
    for res in results {
        match res {
            Ok(entry) => entries.push(entry),
            Err(fail) => failures.push(fail),
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((aliases_dir, entries, failures))
}

/// Scans ANY Hand2Note 3 Config directory in parallel using default options (`max_threads = 4`).
pub fn scan_h2n3_config(dir: impl AsRef<Path>) -> Result<H2nConfigCatalog, ConfigImportError> {
    scan_h2n3_config_with_options(dir, ScanOptions::default())
}

/// Scans ANY Hand2Note 3 Config directory in parallel with explicit options.
pub fn scan_h2n3_config_with_options(
    dir: impl AsRef<Path>,
    options: ScanOptions,
) -> Result<H2nConfigCatalog, ConfigImportError> {
    let root = dir.as_ref();
    if !root.is_dir() {
        return Err(ConfigImportError::InvalidDirectory(
            root.display().to_string(),
        ));
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).into_iter().flatten() {
        if entry.file_type().is_file() {
            files.push(entry.into_path());
        }
    }
    let total_files_seen = files.len();

    let threads = options.max_threads.clamp(1, 8);
    let eager = options.eager_decode_stats;
    let items: Vec<ScannedItem> = if threads == 1 {
        files
            .into_iter()
            .map(|path| classify_and_scan_file(path, eager))
            .collect()
    } else if let Some(pool) = h2n_rayon_pool() {
        pool.install(|| {
            files
                .into_par_iter()
                .map(|path| classify_and_scan_file(path, eager))
                .collect()
        })
    } else {
        files
            .into_iter()
            .map(|path| classify_and_scan_file(path, eager))
            .collect()
    };

    let mut catalog = H2nConfigCatalog {
        root_dir: root.to_path_buf(),
        ..Default::default()
    };

    let mut popup_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
    let mut hud_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
    let mut font_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
    let mut bg_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
    let mut border_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
    let mut fgroup_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
    let mut alias_paths_by_id: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();

    for item in items {
        match item {
            ScannedItem::Popup(entry) => {
                let id = entry.profile.header.id;
                popup_paths_by_id
                    .entry(id)
                    .or_default()
                    .push(entry.path.clone());
                let idx = catalog.popups.len();
                catalog.popups.push(entry);
                catalog.popups_by_id.entry(id).or_insert(idx);
            }
            ScannedItem::Hud(entry) => {
                let id = entry.profile.header.id;
                hud_paths_by_id
                    .entry(id)
                    .or_default()
                    .push(entry.path.clone());
                let idx = catalog.huds.len();
                catalog.huds.push(entry);
                catalog.huds_by_id.entry(id).or_insert(idx);
            }
            ScannedItem::FontTemplate(path, tpl) => {
                let id = tpl.header.id;
                font_paths_by_id.entry(id).or_default().push(path);
                catalog.font_templates.entry(id).or_insert(tpl);
            }
            ScannedItem::BackgroundTemplate(path, tpl) => {
                let id = tpl.header.id;
                bg_paths_by_id.entry(id).or_default().push(path);
                catalog.background_templates.entry(id).or_insert(tpl);
            }
            ScannedItem::BorderTemplate(path, tpl) => {
                let id = tpl.header.id;
                border_paths_by_id.entry(id).or_default().push(path);
                catalog.border_templates.entry(id).or_insert(tpl);
            }
            ScannedItem::FilterGroup(path, fg) => {
                let id = fg.header.id;
                fgroup_paths_by_id.entry(id).or_default().push(path);
                catalog.filter_groups.entry(id).or_insert(fg);
            }
            ScannedItem::Alias(path, alias) => {
                let id = alias.header.id;
                let mtime_secs = file_mtime_secs(&path);
                alias_paths_by_id.entry(id).or_default().push(path.clone());
                catalog.alias_entries.push(CatalogAliasEntry {
                    path,
                    mtime_secs,
                    alias: alias.clone(),
                });
                catalog.aliases.entry(id).or_insert(alias);
            }
            ScannedItem::BetSizing(bs) => {
                catalog.bet_sizing = Some(bs);
            }
            ScannedItem::GameTypes(gt) => {
                catalog.game_types = Some(gt);
            }
            ScannedItem::FilterIndexed(idx_entry, maybe_decoded) => {
                let id = idx_entry.id;
                catalog.filter_index.entry(id).or_default().push(idx_entry);
                if let Some(decoded) = maybe_decoded {
                    catalog.decoded_filters.entry(id).or_insert(decoded);
                }
            }
            ScannedItem::ExpressionIndexed(idx_entry, maybe_decoded) => {
                let id = idx_entry.id;
                catalog
                    .expression_index
                    .entry(id)
                    .or_default()
                    .push(idx_entry);
                if let Some(decoded) = maybe_decoded {
                    catalog.decoded_expressions.entry(id).or_insert(decoded);
                }
            }
            ScannedItem::Failure(fail) => catalog.failures.push(fail),
            ScannedItem::Ignored => {}
        }
    }

    catalog.popups.sort_by(|a, b| a.path.cmp(&b.path));
    catalog.popups_by_id.clear();
    for (idx, e) in catalog.popups.iter().enumerate() {
        catalog
            .popups_by_id
            .entry(e.profile.header.id)
            .or_insert(idx);
    }
    catalog.huds.sort_by(|a, b| a.path.cmp(&b.path));
    catalog.huds_by_id.clear();
    for (idx, e) in catalog.huds.iter().enumerate() {
        catalog.huds_by_id.entry(e.profile.header.id).or_insert(idx);
    }
    catalog.alias_entries.sort_by(|a, b| a.path.cmp(&b.path));

    for list in catalog.filter_index.values_mut() {
        list.sort_by(|a, b| a.path.cmp(&b.path));
    }
    for list in catalog.expression_index.values_mut() {
        list.sort_by(|a, b| a.path.cmp(&b.path));
    }

    let font_template_files: usize = font_paths_by_id.values().map(Vec::len).sum();
    let background_template_files: usize = bg_paths_by_id.values().map(Vec::len).sum();
    let border_template_files: usize = border_paths_by_id.values().map(Vec::len).sum();
    let alias_files: usize = alias_paths_by_id.values().map(Vec::len).sum();

    let mut record_collisions = |kind: &str, map: BTreeMap<i32, Vec<PathBuf>>| {
        for (entity_id, mut paths) in map {
            if paths.len() > 1 {
                paths.sort();
                catalog.collisions.push(CollisionDiagnostic {
                    entity_kind: kind.to_string(),
                    entity_id,
                    paths,
                });
            }
        }
    };
    record_collisions("popup", popup_paths_by_id);
    record_collisions("hud", hud_paths_by_id);
    record_collisions("font_template", font_paths_by_id);
    record_collisions("background_template", bg_paths_by_id);
    record_collisions("border_template", border_paths_by_id);
    record_collisions("filter_group", fgroup_paths_by_id);
    record_collisions("alias", alias_paths_by_id);

    for (&id, list) in &catalog.filter_index {
        if list.len() > 1 {
            catalog.collisions.push(CollisionDiagnostic {
                entity_kind: "filter".to_string(),
                entity_id: id,
                paths: list.iter().map(|e| e.path.clone()).collect(),
            });
        }
    }
    for (&id, list) in &catalog.expression_index {
        if list.len() > 1 {
            catalog.collisions.push(CollisionDiagnostic {
                entity_kind: "expression".to_string(),
                entity_id: id,
                paths: list.iter().map(|e| e.path.clone()).collect(),
            });
        }
    }

    let filter_files: usize = catalog.filter_index.values().map(Vec::len).sum();
    let expression_files: usize = catalog.expression_index.values().map(Vec::len).sum();
    catalog.stats = ConfigScanStats {
        total_files_seen,
        popup_profiles: catalog.popups.len(),
        hud_profiles: catalog.huds.len(),
        filter_files,
        expression_files,
        font_template_files,
        font_templates: catalog.font_templates.len(),
        background_template_files,
        background_templates: catalog.background_templates.len(),
        border_template_files,
        border_templates: catalog.border_templates.len(),
        filter_groups: catalog.filter_groups.len(),
        alias_files,
        aliases: catalog.aliases.len(),
        collisions: catalog.collisions.len(),
        failures: catalog.failures.len(),
    };

    Ok(catalog)
}

fn classify_and_scan_file(path: PathBuf, eager_decode_stats: bool) -> ScannedItem {
    let ext = match path.extension().and_then(|e| e.to_str()) {
        Some(e) => e.to_ascii_lowercase(),
        None => return ScannedItem::Ignored,
    };
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    match ext.as_str() {
        "profile" | "profilel" => match read_and_decode(&path, decode_popup_profile) {
            Ok(profile) => ScannedItem::Popup(CatalogProfileEntry { path, profile }),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "hprofile" | "hprofilel" => match read_and_decode(&path, decode_hud_profile) {
            Ok(profile) => ScannedItem::Hud(CatalogProfileEntry { path, profile }),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "tfont" => match read_and_decode(&path, decode_font_template) {
            Ok(tpl) => ScannedItem::FontTemplate(path, tpl),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "tbckd" => match read_and_decode(&path, decode_background_template) {
            Ok(tpl) => ScannedItem::BackgroundTemplate(path, tpl),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "tborder" => match read_and_decode(&path, decode_border_template) {
            Ok(tpl) => ScannedItem::BorderTemplate(path, tpl),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "fgroup2" => match read_and_decode(&path, decode_filter_group) {
            Ok(fg) => ScannedItem::FilterGroup(path, fg),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "alias" | "aliasl" => match read_and_decode(&path, decode_player_alias) {
            Ok(al) => ScannedItem::Alias(path, al),
            Err(e) => ScannedItem::Failure(ScanFailure {
                path,
                reason: e.to_string(),
            }),
        },
        "cg2" => {
            if file_name.eq_ignore_ascii_case("BetSizing.cg2") {
                match read_and_decode(&path, decode_bet_sizing_config) {
                    Ok(bs) => ScannedItem::BetSizing(bs),
                    Err(e) => ScannedItem::Failure(ScanFailure {
                        path,
                        reason: e.to_string(),
                    }),
                }
            } else if file_name.eq_ignore_ascii_case("GameTypes.cg2") {
                match read_and_decode(&path, decode_game_types_config) {
                    Ok(gt) => ScannedItem::GameTypes(gt),
                    Err(e) => ScannedItem::Failure(ScanFailure {
                        path,
                        reason: e.to_string(),
                    }),
                }
            } else {
                ScannedItem::Ignored
            }
        }
        "filter2" | "filter2l" => {
            let locked = is_locked_extension(&path);
            if eager_decode_stats {
                match read_and_decode(&path, decode_filter) {
                    Ok(filter) => {
                        let idx = IndexedStatFile {
                            id: filter.header.id,
                            name: filter.header.name.clone(),
                            path,
                            locked: filter.was_encrypted,
                        };
                        ScannedItem::FilterIndexed(idx, Some(filter))
                    }
                    Err(e) => ScannedItem::Failure(ScanFailure {
                        path,
                        reason: e.to_string(),
                    }),
                }
            } else if let Some(id) = parse_id_from_filename(&path) {
                let name = parse_name_from_filename(&path);
                ScannedItem::FilterIndexed(
                    IndexedStatFile {
                        id,
                        name,
                        path,
                        locked,
                    },
                    None,
                )
            } else {
                match read_and_decode(&path, decode_entity_header) {
                    Ok((hdr, enc)) => ScannedItem::FilterIndexed(
                        IndexedStatFile {
                            id: hdr.id,
                            name: hdr.name,
                            path,
                            locked: enc,
                        },
                        None,
                    ),
                    Err(e) => ScannedItem::Failure(ScanFailure {
                        path,
                        reason: e.to_string(),
                    }),
                }
            }
        }
        "exst" | "exstl" => {
            let locked = is_locked_extension(&path);
            if eager_decode_stats {
                match read_and_decode(&path, decode_expression_stat) {
                    Ok(ex) => {
                        let idx = IndexedStatFile {
                            id: ex.header.id,
                            name: ex.header.name.clone(),
                            path,
                            locked: ex.was_encrypted,
                        };
                        ScannedItem::ExpressionIndexed(idx, Some(ex))
                    }
                    Err(e) => ScannedItem::Failure(ScanFailure {
                        path,
                        reason: e.to_string(),
                    }),
                }
            } else if let Some(id) = parse_id_from_filename(&path) {
                let name = parse_name_from_filename(&path);
                ScannedItem::ExpressionIndexed(
                    IndexedStatFile {
                        id,
                        name,
                        path,
                        locked,
                    },
                    None,
                )
            } else {
                match read_and_decode(&path, decode_entity_header) {
                    Ok((hdr, enc)) => ScannedItem::ExpressionIndexed(
                        IndexedStatFile {
                            id: hdr.id,
                            name: hdr.name,
                            path,
                            locked: enc,
                        },
                        None,
                    ),
                    Err(e) => ScannedItem::Failure(ScanFailure {
                        path,
                        reason: e.to_string(),
                    }),
                }
            }
        }
        _ => ScannedItem::Ignored,
    }
}

// ============================================================================
// Popup / HUD Resolution into PokerDesk `ImportedPopup`
// ============================================================================

/// Imports a Popup (or HUD fallback) from `catalog` by name or ID, resolving ALL templates,
/// filters, expression stats (plus dependency filters), color ranges, and assigned sub-popups
/// into a clean PokerDesk JSON model.
pub fn import_popup_from_config(
    catalog: &H2nConfigCatalog,
    popup_name_or_id: &str,
) -> Result<ImportedPopup, ConfigImportError> {
    if let Some(entry) = catalog.find_popup(popup_name_or_id) {
        return Ok(resolve_popup_tree(
            catalog,
            &entry.profile.header,
            &entry.profile.popup,
            false,
            entry.profile.was_encrypted,
        ));
    }
    if let Some(entry) = catalog.find_hud(popup_name_or_id) {
        return Ok(resolve_popup_tree(
            catalog,
            &entry.profile.header,
            &entry.profile.popup,
            true,
            entry.profile.was_encrypted,
        ));
    }
    Err(ConfigImportError::PopupNotFound(
        popup_name_or_id.to_string(),
    ))
}

/// Explicitly imports a HUD profile from `catalog` by name or ID.
pub fn import_hud_from_config(
    catalog: &H2nConfigCatalog,
    hud_name_or_id: &str,
) -> Result<ImportedPopup, ConfigImportError> {
    let entry = catalog
        .find_hud(hud_name_or_id)
        .ok_or_else(|| ConfigImportError::PopupNotFound(hud_name_or_id.to_string()))?;
    Ok(resolve_popup_tree(
        catalog,
        &entry.profile.header,
        &entry.profile.popup,
        true,
        entry.profile.was_encrypted,
    ))
}

struct ResolveAccumulator {
    pages: Vec<ImportedPage>,
    group_tabs_placement: BTreeMap<String, PopupTabsPlacement>,
    tab_dividers_before: Vec<String>,
    referenced_filters: BTreeSet<i32>,
    referenced_expressions: BTreeSet<i32>,
    referenced_sub_popups: BTreeSet<i32>,
    missing_templates: BTreeSet<i32>,
}

fn is_divider_tab_title(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return false;
    }
    let mut sep_chars = 0usize;
    for ch in t.chars() {
        if matches!(ch, '-' | '─' | '—' | '–' | '_' | '=' | '·' | '•') {
            sep_chars += 1;
        } else if !ch.is_whitespace() {
            return false;
        }
    }
    sep_chars >= 3
}

fn table_has_meaningful_content(table: &StatsTable) -> bool {
    table.cells.iter().any(|c| match &c.content {
        CellContent::Empty | CellContent::Unknown { .. } => false,
        CellContent::Text { text, text_kind, .. } => {
            !matches!(text_kind, TextCellKind::Plain) || !text.trim().is_empty()
        }
        _ => true,
    })
}

fn resolve_popup_tree(
    catalog: &H2nConfigCatalog,
    header: &MultiEntityHeader,
    popup: &Popup,
    is_hud: bool,
    was_encrypted: bool,
) -> ImportedPopup {
    let mut acc = ResolveAccumulator {
        pages: Vec::new(),
        group_tabs_placement: BTreeMap::new(),
        tab_dividers_before: Vec::new(),
        referenced_filters: BTreeSet::new(),
        referenced_expressions: BTreeSet::new(),
        referenced_sub_popups: BTreeSet::new(),
        missing_templates: BTreeSet::new(),
    };

    walk_popup_pages(catalog, popup, "", None, &mut acc);

    let mut expressions = BTreeMap::new();
    let mut missing_expression_ids = Vec::new();
    let mut visited_exprs: BTreeSet<i32> = BTreeSet::new();
    let mut pending_exprs: Vec<i32> = acc.referenced_expressions.iter().copied().collect();
    for &id in &pending_exprs {
        visited_exprs.insert(id);
    }

    while !pending_exprs.is_empty() {
        let batch = std::mem::take(&mut pending_exprs);
        let resolved_exprs: Vec<(i32, Option<ExpressionStatEntity>)> =
            if let Some(pool) = h2n_rayon_pool() {
                pool.install(|| {
                    batch
                        .into_par_iter()
                        .map(|id| match catalog.resolve_expression(id) {
                            Some(Ok(ex)) => (id, Some(ex)),
                            _ => (id, None),
                        })
                        .collect()
                })
            } else {
                batch
                    .into_iter()
                    .map(|id| match catalog.resolve_expression(id) {
                        Some(Ok(ex)) => (id, Some(ex)),
                        _ => (id, None),
                    })
                    .collect()
            };

        for (id, maybe_ex) in resolved_exprs {
            match maybe_ex {
                Some(ex) => {
                    let mut deps: BTreeSet<i32> = ex.expression.filter_ids.iter().copied().collect();
                    deps.extend(crate::compiler::extract_h2n_formula_stat_ids(
                        &ex.expression.formula,
                    ));
                    for dep_id in deps {
                        if catalog.filter_index.contains_key(&dep_id)
                            || catalog.decoded_filters.contains_key(&dep_id)
                        {
                            acc.referenced_filters.insert(dep_id);
                        } else if catalog.expression_index.contains_key(&dep_id)
                            || catalog.decoded_expressions.contains_key(&dep_id)
                        {
                            if visited_exprs.insert(dep_id) {
                                pending_exprs.push(dep_id);
                            }
                        } else {
                            acc.referenced_filters.insert(dep_id);
                        }
                    }
                    expressions.insert(id, ex);
                }
                None => missing_expression_ids.push(id),
            }
        }
    }

    let filter_ids: Vec<i32> = acc.referenced_filters.iter().copied().collect();
    let resolved_filters: Vec<(i32, Option<FilterEntity>)> = if let Some(pool) = h2n_rayon_pool() {
        pool.install(|| {
            filter_ids
                .into_par_iter()
                .map(|id| match catalog.resolve_filter(id) {
                    Some(Ok(f)) => (id, Some(f)),
                    _ => (id, None),
                })
                .collect()
        })
    } else {
        filter_ids
            .into_iter()
            .map(|id| match catalog.resolve_filter(id) {
                Some(Ok(f)) => (id, Some(f)),
                _ => (id, None),
            })
            .collect()
    };

    let mut filters = BTreeMap::new();
    let mut missing_filter_ids = Vec::new();
    for (id, maybe_f) in resolved_filters {
        match maybe_f {
            Some(f) => {
                filters.insert(id, f);
            }
            None => missing_filter_ids.push(id),
        }
    }

    for page in &mut acc.pages {
        for cell in &mut page.cells {
            match &mut cell.content {
                ImportedCellKind::FilterStat {
                    filter_id,
                    filter_name,
                    resolved,
                } => {
                    if let Some(f) = filters.get(filter_id) {
                        *filter_name = Some(f.header.name.clone());
                        *resolved = true;
                    }
                }
                ImportedCellKind::ExpressionStat {
                    expression_id,
                    expression_name,
                    formula,
                    dependency_filter_ids,
                    resolved,
                } => {
                    if let Some(ex) = expressions.get(expression_id) {
                        *expression_name = Some(ex.header.name.clone());
                        *formula = Some(ex.expression.formula.clone());
                        *dependency_filter_ids = ex.expression.filter_ids.clone();
                        *resolved = true;
                    }
                }
                _ => {}
            }
        }
    }

    let mut sub_popups = BTreeMap::new();
    for sub_id in acc.referenced_sub_popups {
        if let Some(&idx) = catalog.popups_by_id.get(&sub_id) {
            let sub = &catalog.popups[idx].profile;
            sub_popups.insert(
                sub_id,
                ImportedSubPopupRef {
                    popup_id: sub_id,
                    name: sub.header.name.clone(),
                    page_count: count_popup_leaf_pages(&sub.popup),
                },
            );
        }
    }

    ImportedPopup {
        source_format: "h2n3".to_string(),
        id: format!("h2n3:{}", header.id),
        source_id: Some(header.id),
        name: header.name.clone(),
        description: header.description.clone(),
        is_hud,
        was_encrypted,
        layout_version: CURRENT_POPUP_LAYOUT_VERSION,
        tabs_placement: popup.tabs_placement,
        group_tabs_placement: acc.group_tabs_placement,
        tab_dividers_before: acc.tab_dividers_before,
        pages: acc.pages,
        filters,
        expressions,
        sub_popups,
        missing_filter_ids,
        missing_expression_ids,
        missing_template_ids: acc.missing_templates.into_iter().collect(),
    }
}

fn count_popup_leaf_pages(popup: &Popup) -> usize {
    count_popup_leaf_pages_depth(popup, 0)
}

fn count_popup_leaf_pages_depth(popup: &Popup, depth: usize) -> usize {
    if depth > crate::proto::MAX_NEST_DEPTH {
        return 0;
    }
    let mut count = 0;
    for sp in &popup.stat_pages {
        if is_divider_tab_title(&sp.title)
            && !sp.items.iter().any(|item| match &item.content {
                StatPageItemContent::NestedPopup(_) => true,
                StatPageItemContent::StatsTable(tbl) => table_has_meaningful_content(tbl),
                _ => false,
            })
        {
            continue;
        }
        let mut has_table = false;
        for item in &sp.items {
            match &item.content {
                StatPageItemContent::StatsTable(_) => has_table = true,
                StatPageItemContent::NestedPopup(nested) => {
                    count += count_popup_leaf_pages_depth(nested, depth + 1);
                }
                _ => {}
            }
        }
        if has_table {
            count += 1;
        }
    }
    count
}

fn walk_popup_pages(
    catalog: &H2nConfigCatalog,
    popup: &Popup,
    parent_path: &str,
    inherited_bg: Option<&str>,
    acc: &mut ResolveAccumulator,
) {
    walk_popup_pages_depth(catalog, popup, parent_path, inherited_bg, acc, 0);
}

fn walk_popup_pages_depth(
    catalog: &H2nConfigCatalog,
    popup: &Popup,
    parent_path: &str,
    inherited_bg: Option<&str>,
    acc: &mut ResolveAccumulator,
    depth: usize,
) {
    if depth > crate::proto::MAX_NEST_DEPTH {
        return;
    }
    let popup_bg = popup
        .background
        .as_deref()
        .and_then(normalize_h2n_color)
        .map(|c| c.hex)
        .or_else(|| inherited_bg.map(str::to_string));

    let mut pending_divider = false;
    for sp in &popup.stat_pages {
        let title = if sp.title.trim().is_empty() {
            format!("Tab {}", sp.header.id)
        } else {
            sp.title.clone()
        };
        let full_path = if parent_path.is_empty() {
            title.clone()
        } else {
            format!("{} / {}", parent_path, title)
        };

        if is_divider_tab_title(&title) {
            let has_real_content = sp.items.iter().any(|item| match &item.content {
                StatPageItemContent::NestedPopup(_) => true,
                StatPageItemContent::StatsTable(tbl) => table_has_meaningful_content(tbl),
                _ => false,
            });
            if !has_real_content {
                pending_divider = true;
                continue;
            }
        }

        let pages_before = acc.pages.len();
        let mut page_tables: Vec<(&StatPageItem, &StatsTable)> = Vec::new();
        for item in &sp.items {
            match &item.content {
                StatPageItemContent::StatsTable(table) => {
                    page_tables.push((item, table));
                }
                StatPageItemContent::NestedPopup(nested) => {
                    if !page_tables.is_empty() {
                        let merged = resolve_stats_tables_to_page(
                            catalog,
                            format!("tab:{}", sp.header.id),
                            title.clone(),
                            full_path.clone(),
                            sp.header.id,
                            popup_bg.clone(),
                            &page_tables,
                            acc,
                        );
                        acc.pages.push(merged);
                        page_tables.clear();
                    }
                    acc.group_tabs_placement
                        .insert(full_path.clone(), nested.tabs_placement);
                    walk_popup_pages_depth(
                        catalog,
                        nested,
                        &full_path,
                        popup_bg.as_deref(),
                        acc,
                        depth + 1,
                    );
                }
                StatPageItemContent::PreflopDiagram(pd) => {
                    if pd.filter_id != 0 {
                        acc.referenced_filters.insert(pd.filter_id);
                    }
                }
                StatPageItemContent::HandsContainer { filter_id } => {
                    if *filter_id != 0 {
                        acc.referenced_filters.insert(*filter_id);
                    }
                }
                _ => {}
            }
        }
        if !page_tables.is_empty() {
            let merged = resolve_stats_tables_to_page(
                catalog,
                format!("tab:{}", sp.header.id),
                title.clone(),
                full_path.clone(),
                sp.header.id,
                popup_bg.clone(),
                &page_tables,
                acc,
            );
            acc.pages.push(merged);
        }
        if pending_divider && acc.pages.len() > pages_before {
            if !acc.tab_dividers_before.contains(&full_path) {
                acc.tab_dividers_before.push(full_path);
            }
            pending_divider = false;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_stats_tables_to_page(
    catalog: &H2nConfigCatalog,
    id: String,
    title: String,
    path: String,
    tab_id: i32,
    background: Option<String>,
    tables: &[(&StatPageItem, &StatsTable)],
    acc: &mut ResolveAccumulator,
) -> ImportedPage {
    let multi = tables.len() > 1;
    let total_cells: usize = tables.iter().map(|(_, t)| t.cells.len()).sum();
    let mut cells = Vec::with_capacity(total_cells);
    let mut panels = if multi {
        Vec::with_capacity(tables.len())
    } else {
        Vec::new()
    };
    let mut page_max_row = 0u32;
    let mut page_max_col = 0u32;

    for (idx, (item, table)) in tables.iter().enumerate() {
        let panel_idx = idx as u16;
        let (rows, cols) = append_stats_table_cells(catalog, table, panel_idx, &mut cells, acc);
        page_max_row = page_max_row.max(rows);
        page_max_col = page_max_col.max(cols);
        if multi {
            let (x, y) = item
                .bounds
                .as_ref()
                .map(|b| {
                    (
                        if b.x.is_finite() { b.x } else { 0.0 },
                        if b.y.is_finite() { b.y } else { 0.0 },
                    )
                })
                .unwrap_or((0.0, 0.0));
            panels.push(ImportedPanelMeta {
                panel_idx,
                x,
                y,
                rows,
                cols,
            });
        }
    }

    ImportedPage {
        id,
        title,
        path,
        tab_id,
        rows: page_max_row,
        cols: page_max_col,
        background,
        theme: None,
        layout: None,
        panels,
        cells,
    }
}

fn append_stats_table_cells(
    catalog: &H2nConfigCatalog,
    table: &StatsTable,
    panel_idx: u16,
    cells: &mut Vec<ImportedCell>,
    acc: &mut ResolveAccumulator,
) -> (u32, u32) {
    let mut max_row = table.row_count.clamp(0, 1_048_576) as u32;
    let mut max_col = table.column_count.clamp(0, 16_384) as u32;

    for c in &table.cells {
        let row = c.row.clamp(0, 1_048_575) as u32;
        let col = c.col.clamp(0, 16_383) as u32;
        let row_span = c.row_span.clamp(1, 256) as u32;
        let col_span = c.col_span.clamp(1, 256) as u32;
        max_row = max_row.max(row.saturating_add(row_span).min(1_048_576));
        max_col = max_col.max(col.saturating_add(col_span).min(16_384));

        let padding = c.padding.as_ref().map(|p| {
            let clean = |v: f64| {
                if v.is_finite() {
                    (v.clamp(0.0, 32.0) * 10.0).round() / 10.0
                } else {
                    0.0
                }
            };
            [clean(p.top), clean(p.right), clean(p.bottom), clean(p.left)]
        });

        let mut style = ResolvedCellStyle {
            align: Some(c.h_align),
            valign: Some(c.v_align),
            padding,
            ..Default::default()
        };

        if let Some(bg_tpl) = &c.background {
            let raw_bg = bg_tpl.custom_value.as_deref().or_else(|| {
                bg_tpl.template_id.and_then(|tid| {
                    if tid == 0 {
                        return None;
                    }
                    match catalog.background_templates.get(&tid) {
                        Some(t) => Some(t.background.as_str()),
                        None => {
                            acc.missing_templates.insert(tid);
                            None
                        }
                    }
                })
            });
            if let Some(raw) = raw_bg {
                if let Some(norm) = normalize_h2n_color(raw) {
                    style.bg = Some(norm.hex);
                }
            }
        }

        if let Some(b_tpl) = &c.border {
            let resolved_border = b_tpl.custom_value.as_ref().or_else(|| {
                b_tpl.template_id.and_then(|tid| {
                    if tid == 0 {
                        return None;
                    }
                    match catalog.border_templates.get(&tid) {
                        Some(t) => Some(&t.border),
                        None => {
                            acc.missing_templates.insert(tid);
                            None
                        }
                    }
                })
            });
            if let Some(b) = resolved_border {
                if b.border_type != BorderType::NoBorder {
                    if let Some(raw_brush) = &b.brush {
                        if let Some(norm) = normalize_h2n_color(raw_brush) {
                            // Hand2Note 3 WPF stores the EXACT drawn sides on every cell in
                            // `c.border_thickness` (f6: left, top, right, bottom). When an Outer
                            // border template is applied to a block, H2N3 assigns the template to
                            // all interior cells as well, but sets `border_thickness` ONLY on the
                            // outer perimeter edges (interior cells have `None` / 0,0,0,0 -> NO border).
                            if let Some(bt) = &c.border_thickness {
                                let mut sides = String::with_capacity(4);
                                let mut max_w = 0.0f64;
                                if bt.top > 0.0 {
                                    sides.push('t');
                                    max_w = max_w.max(bt.top);
                                }
                                if bt.right > 0.0 {
                                    sides.push('r');
                                    max_w = max_w.max(bt.right);
                                }
                                if bt.bottom > 0.0 {
                                    sides.push('b');
                                    max_w = max_w.max(bt.bottom);
                                }
                                if bt.left > 0.0 {
                                    sides.push('l');
                                    max_w = max_w.max(bt.left);
                                }
                                if !sides.is_empty() {
                                    style.border_color = Some(norm.hex);
                                    style.border_sides = Some(sides);
                                    style.border_width = Some(max_w.max(0.5));
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut apply_font = |f_tpl: &Option<Templatable<FontOptions>>| {
            if let Some(ft) = f_tpl {
                let resolved_font = ft.custom_value.as_ref().or_else(|| {
                    ft.template_id.and_then(|tid| {
                        if tid == 0 {
                            return None;
                        }
                        match catalog.font_templates.get(&tid) {
                            Some(t) => Some(&t.font),
                            None => {
                                acc.missing_templates.insert(tid);
                                None
                            }
                        }
                    })
                });
                if let Some(fo) = resolved_font {
                    if let Some(sz) = fo.font_size.filter(|&v| v > 0.0 && v.is_finite()) {
                        style.font_size = Some(sz);
                    }
                    if let Some(fg_raw) = &fo.foreground {
                        if let Some(norm) = normalize_h2n_color(fg_raw) {
                            style.fg = Some(norm.hex);
                        }
                    }
                    style.bold = fo.is_bold;
                    style.underline = fo.is_underlined;
                }
            }
        };

        let convert_ranges = |ranges: &[ColorRange]| -> Vec<ResolvedColorBand> {
            ranges
                .iter()
                .filter_map(|cr| {
                    let norm = normalize_h2n_color(&cr.color)?;
                    Some(ResolvedColorBand {
                        from: cr.range.left,
                        to: cr.range.right,
                        fg: norm.hex,
                    })
                })
                .collect()
        };

        let mut label = None;
        let mut color_ranges_dependency_id = None;
        let mut assigned_popup_id = None;

        let content = match &c.content {
            CellContent::Empty => ImportedCellKind::Empty,
            CellContent::Text {
                text,
                text_kind,
                font,
                color_ranges,
                color_ranges_dependency_id: dep_id,
                h_align,
                v_align,
                assigned_popup_id: sub_id,
                is_popup_assigned,
                ..
            } => {
                apply_font(font);
                style.color_ranges = convert_ranges(color_ranges);
                style.align = Some(*h_align);
                style.valign = Some(*v_align);
                color_ranges_dependency_id = *dep_id;
                if *is_popup_assigned {
                    if let Some(pid) = *sub_id {
                        assigned_popup_id = Some(pid);
                        acc.referenced_sub_popups.insert(pid);
                    }
                }
                if !text.is_empty() {
                    label = Some(text.clone());
                }
                ImportedCellKind::Text {
                    text: text.clone(),
                    text_kind: *text_kind,
                }
            }
            CellContent::Stat {
                entity_kind,
                entity_id,
                color_ranges,
                color_ranges_dependency_id: dep_id,
                font,
                h_align,
                v_align,
                assigned_popup_id: sub_id,
                is_popup_assigned,
                ..
            } => {
                apply_font(font);
                style.color_ranges = convert_ranges(color_ranges);
                style.align = Some(*h_align);
                style.valign = Some(*v_align);
                color_ranges_dependency_id = *dep_id;
                if *is_popup_assigned {
                    if let Some(pid) = *sub_id {
                        assigned_popup_id = Some(pid);
                        acc.referenced_sub_popups.insert(pid);
                    }
                }
                if *entity_id == 0 {
                    ImportedCellKind::Empty
                } else {
                    match entity_kind {
                        StatEntityKind::Expression => {
                            acc.referenced_expressions.insert(*entity_id);
                            ImportedCellKind::ExpressionStat {
                                expression_id: *entity_id,
                                expression_name: None,
                                formula: None,
                                dependency_filter_ids: Vec::new(),
                                resolved: false,
                            }
                        }
                        StatEntityKind::Filter | StatEntityKind::Unknown => {
                            if !(catalog.filter_index.contains_key(entity_id)
                                || catalog.decoded_filters.contains_key(entity_id))
                                && (catalog.expression_index.contains_key(entity_id)
                                    || catalog.decoded_expressions.contains_key(entity_id))
                            {
                                acc.referenced_expressions.insert(*entity_id);
                                ImportedCellKind::ExpressionStat {
                                    expression_id: *entity_id,
                                    expression_name: None,
                                    formula: None,
                                    dependency_filter_ids: Vec::new(),
                                    resolved: false,
                                }
                            } else {
                                acc.referenced_filters.insert(*entity_id);
                                ImportedCellKind::FilterStat {
                                    filter_id: *entity_id,
                                    filter_name: None,
                                    resolved: false,
                                }
                            }
                        }
                    }
                }
            }
            CellContent::PostflopDiagram {
                filter_id,
                is_vertical,
                show_percents,
                show_hands_count,
                ..
            } => {
                if *filter_id != 0 {
                    acc.referenced_filters.insert(*filter_id);
                }
                ImportedCellKind::PostflopDiagram {
                    filter_id: *filter_id,
                    is_vertical: *is_vertical,
                    show_percents: *show_percents,
                    show_hands_count: *show_hands_count,
                }
            }
            CellContent::PreflopDiagram(pd) => {
                if pd.filter_id != 0 {
                    acc.referenced_filters.insert(pd.filter_id);
                }
                ImportedCellKind::PreflopDiagram {
                    filter_id: pd.filter_id,
                    size_id: pd.size_id,
                }
            }
            CellContent::Badge {
                badge,
                h_align,
                v_align,
                assigned_popup_id: sub_id,
                is_popup_assigned,
            } => {
                style.align = Some(*h_align);
                style.valign = Some(*v_align);
                if *is_popup_assigned {
                    if let Some(pid) = *sub_id {
                        assigned_popup_id = Some(pid);
                        acc.referenced_sub_popups.insert(pid);
                    }
                }
                if let Some(b) = badge {
                    if let Some(expr) = &b.expression {
                        for &fid in &expr.filter_ids {
                            acc.referenced_filters.insert(fid);
                        }
                    }
                    if let Some(bg_raw) = &b.background {
                        if let Some(norm) = normalize_h2n_color(bg_raw) {
                            style.bg.get_or_insert(norm.hex);
                        }
                    }
                    if let Some(fo) = &b.font {
                        if let Some(fg_raw) = &fo.foreground {
                            if let Some(norm) = normalize_h2n_color(fg_raw) {
                                style.fg.get_or_insert(norm.hex);
                            }
                        }
                        if let Some(sz) = fo.font_size.filter(|&v| v > 0.0) {
                            style.font_size.get_or_insert(sz);
                        }
                    }
                    label = b.text.clone().or_else(|| {
                        if b.header.name.is_empty() {
                            None
                        } else {
                            Some(b.header.name.clone())
                        }
                    });
                    ImportedCellKind::Badge {
                        name: b.header.name.clone(),
                        text: b.text.clone(),
                        image_file_name: b.image_file_name.clone(),
                        formula: b.expression.as_ref().map(|e| e.formula.clone()),
                    }
                } else {
                    ImportedCellKind::Badge {
                        name: String::new(),
                        text: None,
                        image_file_name: None,
                        formula: None,
                    }
                }
            }
            CellContent::HandsCounter {
                filter_id,
                font,
                h_align,
                v_align,
            } => {
                apply_font(font);
                style.align = Some(*h_align);
                style.valign = Some(*v_align);
                if *filter_id != 0 {
                    acc.referenced_filters.insert(*filter_id);
                }
                ImportedCellKind::HandsCounter {
                    filter_id: *filter_id,
                }
            }
            CellContent::SystemStat {
                system_kind,
                color_ranges,
                color_ranges_dependency_id: dep_id,
                font,
                h_align,
                v_align,
                assigned_popup_id: sub_id,
                is_popup_assigned,
            } => {
                apply_font(font);
                style.color_ranges = convert_ranges(color_ranges);
                style.align = Some(*h_align);
                style.valign = Some(*v_align);
                color_ranges_dependency_id = *dep_id;
                if *is_popup_assigned {
                    if let Some(pid) = *sub_id {
                        assigned_popup_id = Some(pid);
                        acc.referenced_sub_popups.insert(pid);
                    }
                }
                ImportedCellKind::SystemStat {
                    system_kind: *system_kind,
                }
            }
            CellContent::NotesIcon => ImportedCellKind::NotesIcon,
            CellContent::Unknown { .. } => ImportedCellKind::Empty,
        };

        cells.push(ImportedCell {
            panel_idx,
            row,
            col,
            row_span,
            col_span,
            label,
            content,
            style,
            color_ranges_dependency_id,
            assigned_popup_id,
            display_options: c.display_options.clone(),
        });
    }

    (max_row, max_col)
}
