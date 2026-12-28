//! PokerDesk CLI (`pokerdesk.exe`) — local offline poker analytics, streaming chunked 100 GB+
//! import, money verification, stats & hand drilldown, Hand2Note 3 Config import (into shared
//! GlobalConfigStore), AntiFraud runner, Python script runner, and local HTTP/UI server launcher.
//!
//! Strictly enforces PokerDesk honesty rules:
//! - Missing / zero-opportunity values render as `"--"`, NEVER `0`.
//! - Strictly NO medians anywhere (only Mean / Sum / n / Min..Max / sigma).
//! - Never auto-labels any player as `"bot"`.
//! - All-in EV is ALWAYS ON during import.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use pd_antifraud::{
    load_or_builtin_profile, run_profile, save_research_run, AntiFraudProfile, RunProfileOptions,
};
use pd_h2n::{
    compile_h2n_popup, import_popup_from_config, resolve_stat_id_in_registry,
    sanitize_imported_popup, scan_h2n3_config, ImportedPopup,
};
use pd_model::{
    canonicalize_and_verify, ActionKind, Card, Currency, GameFormat, GameType, Position,
    QuarantineReason, Room, Street, UNIT_SCALE,
};
use pd_parsers::archive::{parse_hands_parallel, stream_hands_from_path_with_errors};
use pd_server::handlers_antifraud::discover_real_antifraud_profiles;
use pd_server::importer::{
    clamp_import_threads, dir_size_bytes, enrich_chunk_from_summaries, finalize_import_summaries,
    hidden_seat_warnings, stream_process_paths_with_dedup_in_dir, DbImportTmpGuard,
    ImportLiveObserver, StreamProgress, SummaryCollector, IMPORT_CHUNK_HANDS,
};
use pd_server::{start_server, start_server_with_config_path, ServerConfig};
use pd_stats::{
    canonical_table_position, compile_custom_stats_two_pass_with_groups, default_registry,
    query_stat_hands, DrilldownFilter, HandSet, QueryFilter, StatEngine, StatRegistry, Subject,
};
#[cfg(feature = "cloud")]
use pd_storage::default_global_config_path;
#[cfg(not(feature = "cloud"))]
use pd_storage::default_offline_config_path;
use pd_storage::{Database, GlobalConfigStore, IngestOptions, PlayerSummaryQuery,
    StoredHand,
};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(
    name = "pokerdesk",
    version = env!("H2N5_APP_VERSION"),
    about = "PokerDesk — High-performance local offline poker analytics platform"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum HandSetArg {
    Act,
    Miss,
    Opp,
}

impl From<HandSetArg> for HandSet {
    fn from(v: HandSetArg) -> Self {
        match v {
            HandSetArg::Act => HandSet::Action,
            HandSetArg::Miss => HandSet::Miss,
            HandSetArg::Opp => HandSet::Opportunity,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Stream-import raw hand histories (files, folders, .gz, .zip) into a .pddb v2 database
    /// in bounded 50k-hand chunks with All-in EV ALWAYS ON (< 500 MB RAM even on 100 GB+).
    Import {
        /// Target .pddb directory (created if missing).
        db: PathBuf,
        /// One or more input files, directories, or archives.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Skip storing duplicate raw `.txt` blocks inside `.pddb` (recommended for 100 GB+ mining archives).
        #[arg(long)]
        no_raw: bool,
        /// Worker threads (clamped to 1..=6, default 4).
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Output JSON summary.
        #[arg(long)]
        json: bool,
    },

    /// Print honest summary metrics for a .pddb database.
    Info {
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },

    /// List players stored in a .pddb database (fast O(log N) read from meta.sqlite::player_summary).
    Players {
        db: PathBuf,
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        json: bool,
    },

    /// Inspect a single hand by hand_uid (H2N Plain view, verbatim raw text, or structured JSON).
    Hand {
        db: PathBuf,
        uid: u64,
        /// Print H2N-style plain text hand view (default).
        #[arg(long, conflicts_with_all = ["raw", "json"])]
        plain: bool,
        /// Print verbatim original raw hand text (if stored during import).
        #[arg(long, conflicts_with_all = ["plain", "json"])]
        raw: bool,
        /// Print full structured canonical JSON.
        #[arg(long, conflicts_with_all = ["plain", "raw"])]
        json: bool,
    },

    /// Instant O(1) rollback of an upload_id (tombstones upload without rewriting segments).
    Rollback {
        db: PathBuf,
        upload_id: u32,
        #[arg(long)]
        json: bool,
    },

    /// Compact active segments, physically purging tombstoned uploads and stale overlays.
    Compact {
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },

    /// Reclassify tournament formats and buy-ins in place from stored raw hand headers (and backfill tournament hashes).
    BackfillFormats {
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },

    /// Parse & verify chip/rake/splash conservation to the cent on raw hand paths (zero silent drops).
    VerifyMoney {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        #[arg(long, default_value_t = 10)]
        show_errors: usize,
        #[arg(long)]
        json: bool,
    },

    /// Verify segment/dictionary bindings, CSR/room parity, and raw-text player integrity of a `.pddb` database.
    Verify {
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },

    /// Compute core built-in stats (or explicit --stat-ids) for a player.
    Stats {
        db: PathBuf,
        #[arg(long)]
        player: String,
        #[arg(long)]
        room: Option<String>,
        /// Optional game format filter (e.g. mtt, pko, mystery_bounty, satellite, flipout, battle_royale, rocket_dash).
        #[arg(long)]
        format: Option<String>,
        /// Minimum tournament buy-in in USD (e.g. 11.0).
        #[arg(long)]
        min_buyin: Option<f64>,
        /// Maximum tournament buy-in in USD (e.g. 33.0).
        #[arg(long)]
        max_buyin: Option<f64>,
        /// Match only tournament hands whose buy-in is unknown.
        #[arg(long)]
        unknown_buyin: bool,
        /// Comma-separated list of specific stat IDs (defaults to the minimal core summary).
        #[arg(long)]
        stat_ids: Option<String>,
        /// Optional custom GlobalConfigStore path or directory (loads saved custom stats / popups read-only).
        #[arg(long)]
        config_path: Option<PathBuf>,
        /// Optional popup ID from `config.sqlite` whose H2N3 stats should also be loaded.
        #[arg(long)]
        popup_id: Option<i64>,
        #[arg(long)]
        json: bool,
    },

    /// Drill down into exact hands for a stat (Action / Miss / Opp, optional A minus B).
    Hands {
        db: PathBuf,
        #[arg(long)]
        player: String,
        #[arg(long)]
        room: Option<String>,
        /// Optional game format filter.
        #[arg(long)]
        format: Option<String>,
        /// Minimum tournament buy-in in USD.
        #[arg(long)]
        min_buyin: Option<f64>,
        /// Maximum tournament buy-in in USD.
        #[arg(long)]
        max_buyin: Option<f64>,
        /// Match only tournament hands whose buy-in is unknown.
        #[arg(long)]
        unknown_buyin: bool,
        #[arg(long)]
        stat: String,
        #[arg(long, value_enum, default_value_t = HandSetArg::Act)]
        set: HandSetArg,
        /// Optional stat ID to subtract (`A minus B`).
        #[arg(long)]
        minus: Option<String>,
        /// Optional custom GlobalConfigStore path or directory (loads saved custom stats / popups read-only).
        #[arg(long)]
        config_path: Option<PathBuf>,
        /// Optional popup ID from `config.sqlite` whose H2N3 stats should also be loaded.
        #[arg(long)]
        popup_id: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        json: bool,
    },

    /// Scan a Hand2Note 3 Config folder and report all popups, HUDs, filters, expressions & aliases.
    H2nScan {
        config_dir: PathBuf,
        #[arg(long)]
        json: bool,
    },

    /// Import one or all Hand2Note 3 popups from Config into shared GlobalConfigStore (`config.sqlite`).
    H2nImport {
        /// Hand2Note 3 Config folder (e.g. `C:\Program Files\Hand2Note\Config`).
        config_dir: PathBuf,
        /// Popup profile name, numeric ID, or `all`.
        popup_name_or_all: String,
        /// Optional custom GlobalConfigStore path or directory (defaults to `%LOCALAPPDATA%\Hand2Note 5\config.sqlite`).
        #[arg(long)]
        config_path: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },

    /// Run a declarative AntiFraud Reduce -> Prove -> Veto JSON profile over .pddb (no auto "bot" labels).
    Antifraud {
        db: PathBuf,
        /// Real JSON profile ID (e.g. `wpn-mtt-v2`, `wpn-mtt-v4`, `wpn-cash-v5-main`) or explicit path to JSON profile.
        #[arg(long)]
        profile: String,
        #[arg(long)]
        min_hands: Option<u64>,
        #[arg(long)]
        room: Option<String>,
        /// Persist the run into meta.sqlite::research_runs (kind="antifraud_run").
        #[arg(long)]
        save: bool,
        #[arg(long)]
        json: bool,
    },

    /// Execute a Python research script against .pddb (injects POKERDESK_DB & POKERDESK_DLL).
    ScriptRun {
        db: PathBuf,
        script: PathBuf,
        /// Optional explicit path to pokerdesk.dll.
        #[arg(long)]
        dll: Option<PathBuf>,
        /// Extra arguments forwarded verbatim to the Python script.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        script_args: Vec<String>,
    },

    /// Start the local Axum HTTP/WS server & bulochka.gg-styled PokerDesk UI.
    Serve {
        /// Optional initial .pddb database directory (or folder containing .pddb directories).
        db_dir: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8787)]
        port: u16,
        #[arg(long, default_value = "ui/dist")]
        ui_dir: PathBuf,
        /// Optional custom shared config directory or `config.sqlite` path.
        #[arg(long)]
        config_dir: Option<PathBuf>,
        #[arg(long)]
        dll: Option<PathBuf>,
    },
}

fn parse_room_opt(raw: Option<&str>) -> Result<Option<Room>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let r = match s.trim().to_ascii_lowercase().as_str() {
        "888" | "888poker" | "poker888" => Room::Poker888,
        "coin" | "coinpoker" => Room::CoinPoker,
        "ps" | "stars" | "pokerstars" => Room::PokerStars,
        "gg" | "ggpoker" => Room::GGPoker,
        "wpn" | "acr" => Room::Wpn,
        "winamax" | "wmx" => Room::Winamax,
        "ipoker" => Room::IPoker,
        "wpt" | "wptglobal" => Room::WptGlobal,
        "chico" | "betonline" => Room::Chico,
        "clubgg" => Room::ClubGG,
        "suprema" => Room::Suprema,
        "clawpoker" | "claw" => Room::ClawPoker,
        "party" | "partypoker" | "bwin" => Room::PartyPoker,
        "pppoker" | "ppp" => Room::PPPoker,
        "pokerdom" | "pdom" => Room::Pokerdom,
        "xpoker" | "x-poker" | "xpk" => Room::XPoker,
        "vbet" => Room::VBet,
        "autopilotpoker" | "autopilot" => Room::AutopilotPoker,
        other => bail!("unknown room '{other}'"),
    };
    Ok(Some(r))
}

fn parse_cli_format_opt(raw: Option<&str>) -> Result<Option<GameFormat>> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let f = match s.trim().to_ascii_lowercase().as_str() {
        "cash" => GameFormat::Cash,
        "mtt" => GameFormat::Mtt,
        "pko" => GameFormat::Pko,
        "mystery" | "mystery_bounty" => GameFormat::MysteryBounty,
        "blast" | "spin" | "blast_spin" => GameFormat::BlastSpin,
        "sng" => GameFormat::Sng,
        "snap" | "zoom" | "snap_zoom" => GameFormat::SnapZoom,
        "aof" | "allin_or_fold" => GameFormat::AllInOrFold,
        "satellite" | "sat" => GameFormat::Satellite,
        "flipout" => GameFormat::Flipout,
        "battle_royale" | "battleroyale" | "br" => GameFormat::BattleRoyale,
        "rocket_dash" | "rocketdash" | "rocket_dash_10bb" => GameFormat::RocketDash,
        other => bail!("unknown format '{other}'"),
    };
    Ok(Some(f))
}

fn build_cli_query_filter(
    format: Option<&str>,
    min_buyin: Option<f64>,
    max_buyin: Option<f64>,
    unknown_buyin: bool,
) -> Result<QueryFilter> {
    let mut q = QueryFilter::new();
    if let Some(fmt) = parse_cli_format_opt(format)? {
        q = q.with_game_format(fmt);
    }
    let min_c = min_buyin.map(|v| (v * 100.0).round() as i32);
    let max_c = max_buyin.map(|v| (v * 100.0).round() as i32);
    if min_c.is_some() || max_c.is_some() {
        q = q.with_buyin_range(min_c, max_c);
    }
    if unknown_buyin {
        q = q.with_only_unknown_buyin(true);
    }
    Ok(q)
}

fn resolve_config_sqlite_path(explicit: Option<&Path>) -> PathBuf {
    let resolved = if let Some(p) = explicit {
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"))
        {
            p.to_path_buf()
        } else {
            p.join("config.sqlite")
        }
    } else {
        #[cfg(feature = "cloud")]
        {
            default_global_config_path()
        }
        #[cfg(not(feature = "cloud"))]
        {
            default_offline_config_path()
        }
    };
    pd_server::state::absolutize_config_path(resolved)
}

fn load_cli_stat_registry(config_path: Option<&Path>, popup_id: Option<i64>) -> Result<StatRegistry> {
    let mut reg = default_registry();
    let cfg_sqlite = resolve_config_sqlite_path(config_path);
    if config_path.is_some() && !cfg_sqlite.exists() {
        bail!("config store not found: {}", cfg_sqlite.display());
    }
    let Some(cfg) = GlobalConfigStore::open_readonly_if_exists(&cfg_sqlite)? else {
        if let Some(pid) = popup_id {
            bail!(
                "popup {pid} requested, but config store does not exist: {}",
                cfg_sqlite.display()
            );
        }
        return Ok(reg);
    };
    if let Some(pid) = popup_id {
        let rec = cfg
            .get_popup(pid)?
            .with_context(|| format!("popup {pid} not found in {}", cfg_sqlite.display()))?;
        let mut imported: ImportedPopup = serde_json::from_str(&rec.layout_json)
            .with_context(|| format!("failed to parse popup {pid} layout_json"))?;
        sanitize_imported_popup(&mut imported);
        let bundle = compile_h2n_popup(&imported);
        reg.merge_from(&bundle.registry);
    }
    let customs = cfg.list_custom_stats(None)?;
    let triples: Vec<(&str, &str, &str)> = customs
        .iter()
        .map(|r| (r.stat_id.as_str(), r.category.as_str(), r.spec_json.as_str()))
        .collect();
    compile_custom_stats_two_pass_with_groups(&mut reg, &triples);
    Ok(reg)
}

fn resolve_player_subject(db: &Database, player: &str, room: Option<Room>) -> Result<(u64, String)> {
    let trimmed = player.trim();
    if trimmed.is_empty() {
        bail!("player selector cannot be empty");
    }
    if let Ok(pid) = trimmed.parse::<u64>() {
        if pid > 0 {
            if let Some(info) = db.get_player(pid)? {
                if let Some(r) = room {
                    if info.room_id != r as u8 {
                        bail!(
                            "player_id {pid} belongs to room '{}', not requested room '{}'",
                            Room::from_u8(info.room_id).as_str(),
                            r.as_str()
                        );
                    }
                }
                return Ok((info.player_id, info.name));
            }
        }
    }
    let matches = db.resolve_players_by_exact_name(trimmed)?;
    if let Some(r) = room {
        let in_room: Vec<_> = matches
            .into_iter()
            .filter(|(_, rid, _)| *rid == r as u8)
            .collect();
        return match in_room.len() {
            0 => bail!("player '{trimmed}' not found in room '{}'", r.as_str()),
            1 => Ok((in_room[0].0, in_room[0].2.clone())),
            n => {
                let ids: Vec<String> = in_room
                    .iter()
                    .take(5)
                    .map(|(pid, _, stored)| format!("{stored} (id={pid})"))
                    .collect();
                let suffix = if n > 5 { ", ..." } else { "" };
                bail!(
                    "ambiguous player '{trimmed}' matched {n} players in room '{}' ({}{suffix}); specify numeric player_id",
                    r.as_str(),
                    ids.join(", ")
                )
            }
        };
    }
    match matches.len() {
        0 => bail!("player '{trimmed}' not found in database"),
        1 => Ok((matches[0].0, matches[0].2.clone())),
        n => {
            let desc: Vec<String> = matches
                .iter()
                .take(5)
                .map(|(pid, rid, stored)| {
                    format!("{stored} ({}, id={pid})", Room::from_u8(*rid).as_str())
                })
                .collect();
            let suffix = if n > 5 { ", ..." } else { "" };
            bail!(
                "ambiguous player '{trimmed}' matched {n} players ({}{suffix}); specify --room or numeric player_id",
                desc.join(", ")
            )
        }
    }
}

fn format_plain_hand(db: &Database, stored: &StoredHand) -> String {
    let h = &stored.hand;
    let bb = h.bb_units.max(1) as f64;
    let scale = UNIT_SCALE as f64;
    let mut out = String::new();

    out.push_str(&format!(
        "Hand #{} | {} | {:?} {:?} | {:.2}/{:.2} ({:?}) | {} players\n",
        h.hand_uid,
        Room::from_u8(h.room_id).as_str(),
        GameType::from_u8(h.game_type),
        GameFormat::from_u8(h.format),
        h.sb_units as f64 / scale,
        h.bb_units as f64 / scale,
        Currency::from_u8(h.currency),
        h.n_players
    ));

    // Boards
    for b in 0..(h.num_boards as usize).min(3) {
        let len = (h.board_lens[b] as usize).min(5);
        if len > 0 {
            let cards: Vec<String> = (0..len)
                .map(|i| Card(h.boards[b * 5 + i]).to_string())
                .collect();
            let prefix = if h.num_boards > 1 {
                format!("Board {}: ", b + 1)
            } else {
                "Board: ".to_string()
            };
            out.push_str(&format!("{prefix}[{}]\n", cards.join(" ")));
        }
    }

    // Seats
    let mut seat_labels: BTreeMap<u8, String> = BTreeMap::new();
    out.push_str("\nSeats:\n");
    let ev_backfill_pending = db.has_ev_overlay_backfill_pending();
    for p in &stored.players {
        let name = db
            .player_name(p.player_id)
            .map(|(_, n)| n.to_string())
            .unwrap_or_else(|| format!("player_{}", p.player_id));
        let pos = Position::from_u8(canonical_table_position(h, p)).as_str();
        seat_labels.insert(p.seat_idx, format!("{pos} {name}"));
        let cards_str = if p.hole_len > 0 {
            let cs: Vec<String> = (0..(p.hole_len as usize).min(6))
                .map(|i| Card(p.hole_cards[i]).to_string())
                .collect();
            format!(" [{}]", cs.join(" "))
        } else {
            String::new()
        };
        let ev_str = if ev_backfill_pending {
            "--".to_string()
        } else {
            format!("{:+.2}bb", p.ev_net_units as f64 / bb)
        };
        out.push_str(&format!(
            "  Seat {} ({:<5}) {:<18} stack={:.1}bb  net={:+.2}bb  ev={}{}\n",
            p.seat_no,
            pos,
            name,
            p.starting_stack as f64 / bb,
            p.net_units as f64 / bb,
            ev_str,
            cards_str
        ));
    }

    // Actions grouped by street
    let mut cur_street: Option<Street> = None;
    for ev in &stored.events {
        let st = Street::from_u8(ev.street);
        if cur_street != Some(st) {
            cur_street = Some(st);
            let st_title = match st {
                Street::Preflop => "PREFLOP",
                Street::Flop => "FLOP",
                Street::Turn => "TURN",
                Street::River => "RIVER",
                Street::Showdown => "SHOWDOWN",
                Street::Meta => "META",
            };
            out.push_str(&format!("\n*** {st_title} ***\n"));
        }
        let actor = seat_labels
            .get(&ev.actor_seat)
            .cloned()
            .unwrap_or_else(|| format!("Seat#{}", ev.actor_seat));
        let act = ActionKind::from_u8(ev.action);
        if ev.amount > 0 {
            let pot_pct_str = if ev.pot_before > 0
                && matches!(act, ActionKind::Bet | ActionKind::Raise | ActionKind::AllIn)
            {
                let eff = if ev.effective_amount > 0 {
                    ev.effective_amount
                } else {
                    ev.amount
                };
                format!(" ({:.1}% pot)", (eff as f64) * 100.0 / (ev.pot_before as f64))
            } else {
                String::new()
            };
            let disp_units = if matches!(act, ActionKind::Raise | ActionKind::AllIn)
                && ev.total_street_bet > 0
            {
                ev.total_street_bet
            } else {
                ev.amount
            };
            let act_verb = match act {
                ActionKind::Raise => "Raise to".to_string(),
                _ => format!("{act:?}"),
            };
            out.push_str(&format!(
                "  {:<24} {} {:.2}bb{} [pot={:.1}bb eff={:.1}bb]\n",
                actor,
                act_verb,
                disp_units as f64 / bb,
                pot_pct_str,
                ev.pot_before as f64 / bb,
                ev.eff_stack_at_decision as f64 / bb
            ));
        } else {
            out.push_str(&format!("  {:<24} {:?}\n", actor, act));
        }
    }

    out
}

fn ensure_existing_pddb(path: &Path) -> Result<()> {
    if !path.join("manifest.json").is_file() {
        bail!(
            "existing .pddb database not found at {} (missing manifest.json)",
            path.display()
        );
    }
    Ok(())
}

fn find_python_sdk_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("bindings").join("python"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("bindings").join("python"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("bindings").join("python"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("bindings").join("python"));
                }
            }
        }
    }
    let mut out = Vec::new();
    for p in candidates {
        if p.join("pokerdesk.py").is_file() {
            let abs = std::fs::canonicalize(&p).unwrap_or(p);
            if !out.contains(&abs) {
                out.push(abs.clone());
            }
            if let Some(bindings_root) = abs.parent() {
                let b_abs = bindings_root.to_path_buf();
                if !out.contains(&b_abs) {
                    out.push(b_abs);
                }
            }
        }
    }
    out
}

fn find_dll_near_exe(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let lib_name = if cfg!(windows) {
        "pokerdesk.dll"
    } else if cfg!(target_os = "macos") {
        "libpokerdesk.dylib"
    } else {
        "libpokerdesk.so"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(lib_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    for rel in [
        format!("target/release/{lib_name}"),
        format!("target/debug/{lib_name}"),
    ] {
        let p = PathBuf::from(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn resolve_initial_db_dir(db_dir: &Path) -> Option<PathBuf> {
    if db_dir.join("manifest.json").is_file() {
        return Some(db_dir.to_path_buf());
    }
    if db_dir
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pddb"))
    {
        return Some(db_dir.to_path_buf());
    }
    if db_dir.is_dir() {
        for entry in walkdir::WalkDir::new(db_dir)
            .max_depth(2)
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_dir() && entry.path().join("manifest.json").is_file() {
                return Some(entry.into_path());
            }
        }
    }
    Some(db_dir.to_path_buf())
}

fn cmd_import(
    db_path: &Path,
    paths: &[PathBuf],
    no_raw: bool,
    threads: usize,
    as_json: bool,
) -> Result<()> {
    for p in paths {
        if !p.exists() {
            bail!("import path not found: {}", p.display());
        }
    }

    let store_raw_text = !no_raw;
    let worker_threads = clamp_import_threads(Some(threads));
    let mut db = Database::open_or_create(db_path)?;

    let source_label = if paths.len() == 1 {
        paths[0].display().to_string()
    } else {
        format!("{} (+{} more)", paths[0].display(), paths.len() - 1)
    };

    let t0 = Instant::now();
    let upload_id = db.begin_streaming_upload(source_label.clone(), IngestOptions { store_raw_text })?;
    let dedup_handle = match db.prepare_dedup_prefilter() {
        Ok(pf) => Arc::new(pf),
        Err(e) => {
            let _ = db.cancel_streaming_upload(upload_id, false);
            return Err(e.into());
        }
    };
    let known_summaries = Arc::new(db.get_tournament_summaries_map().unwrap_or_default());

    let cancel = Arc::new(AtomicBool::new(false));
    let bytes_read_counter = Arc::new(AtomicU64::new(0));
    let fast_deduped_counter = Arc::new(AtomicU64::new(0));

    let mut chunk_idx = 0u64;
    let mut cum_parsed = 0u64;
    let mut cum_inserted = 0u64;
    let mut cum_deduped = 0u64;
    let mut cum_merged = 0u64;
    let mut cum_quarantined = 0u64;

    if !as_json {
        println!(
            "Streaming import -> {} (upload #{upload_id}, chunk={IMPORT_CHUNK_HANDS}, threads={worker_threads}, allin_ev=ON, store_raw_text={store_raw_text})",
            db_path.display()
        );
    }

    struct CliImportObserver {
        as_json: bool,
        warnings: std::sync::Mutex<Vec<String>>,
        entry_errors: std::sync::Mutex<Vec<String>>,
    }
    impl ImportLiveObserver for CliImportObserver {
        fn on_phase(&self, _: &str, _: Option<&str>) {}
        fn on_discovered(&self, _: u64, _: u64) {}
        fn on_file_started(&self, _: &str) {}
        fn on_file_finished(&self, _: u64) {}
        fn on_warning(&self, msg: String) {
            if !self.as_json {
                eprintln!("  [warn] {msg}");
            }
            if let Ok(mut g) = self.warnings.lock() {
                g.push(msg);
            }
        }
        fn on_entry_error(&self, source: &str, msg: &str) {
            if let Ok(mut g) = self.entry_errors.lock() {
                g.push(format!("{source}: {msg}"));
            }
        }
    }

    type ParsedChunkMsg = (
        Vec<pd_model::CanonicalHand>,
        Vec<(String, String, QuarantineReason)>,
        StreamProgress,
    );
    let (chunk_tx, chunk_rx) = std::sync::mpsc::sync_channel::<ParsedChunkMsg>(0);
    let tmp_guard = DbImportTmpGuard::for_db(db_path);
    let tmp_extract_path = tmp_guard.path().to_path_buf();
    let obs = CliImportObserver {
        as_json,
        warnings: std::sync::Mutex::new(Vec::new()),
        entry_errors: std::sync::Mutex::new(Vec::new()),
    };
    let collector = SummaryCollector::new(&obs);

    let stream_res: Result<(bool, u64, Vec<String>)> = std::thread::scope(|s| {
        let cancel_prod = cancel.clone();
        let bytes_prod = bytes_read_counter.clone();
        let fd_prod = fast_deduped_counter.clone();
        let dedup_prod = dedup_handle.clone();
        let obs_ref = &collector;

        let prod = std::thread::Builder::new()
            .name("pd-cli-import-prod".to_string())
            .stack_size(4 * 1024 * 1024)
            .spawn_scoped(s, move || {
                let res = stream_process_paths_with_dedup_in_dir(
                    paths,
                    store_raw_text,
                    worker_threads,
                    Some(&tmp_extract_path),
                    cancel_prod,
                    bytes_prod,
                    None,
                    Some(fd_prod),
                    Some(dedup_prod),
                    obs_ref,
                    |_prog| {},
                    |canonical, quarantined, prog| {
                        chunk_tx
                            .send((canonical, quarantined, prog.clone()))
                            .map_err(|_| anyhow::anyhow!("import writer stopped early"))?;
                        Ok(())
                    },
                );
                drop(chunk_tx);
                res
            })
            .context("spawn pd-cli import producer thread")?;

        let mut write_err: Option<anyhow::Error> = None;
        while let Ok((mut canonical, quarantined, prog)) = chunk_rx.recv() {
            chunk_idx += 1;
            if !known_summaries.is_empty() {
                enrich_chunk_from_summaries(&mut canonical, &known_summaries);
            }
            match db.append_upload_chunk(upload_id, canonical, quarantined) {
                Ok(rec) => {
                    cum_parsed += rec.hands_parsed;
                    cum_inserted += rec.hands_inserted;
                    cum_deduped += rec.hands_deduped;
                    cum_merged += rec.cards_merged;
                    cum_quarantined += rec.hands_quarantined;

                    if !as_json {
                        let fd_now = fast_deduped_counter.load(Ordering::Relaxed);
                        let disp_parsed = cum_parsed + fd_now;
                        let disp_deduped = cum_deduped + fd_now;
                        let elapsed = t0.elapsed().as_secs_f64();
                        let hps = if elapsed > 0.0 {
                            (disp_parsed as f64) / elapsed
                        } else {
                            0.0
                        };
                        let pct = if prog.bytes_total > 0 {
                            (prog.bytes_read as f64) * 100.0 / (prog.bytes_total as f64)
                        } else {
                            100.0
                        };
                        println!(
                            "  Chunk #{chunk_idx:>4} | {pct:5.1}% ({}/{}) | parsed={disp_parsed} inserted={cum_inserted} deduped={disp_deduped} merged={cum_merged} quar={cum_quarantined} | {hps:.0} h/s",
                            prog.files_done, prog.files_total
                        );
                        let _ = io::stdout().flush();
                    }
                }
                Err(e) => {
                    cancel.store(true, Ordering::Relaxed);
                    write_err = Some(e.into());
                    break;
                }
            }
        }
        drop(chunk_rx);

        let prod_res = prod
            .join()
            .map_err(|_| anyhow::anyhow!("import producer thread panicked"))?;
        if let Some(e) = write_err {
            return Err(e);
        }
        prod_res
    });

    let collected_sums = collector.take_summaries();
    let (receipt, summaries_imported) = match stream_res {
        Ok((_, fast_deduped, fast_rooms)) => {
            if fast_deduped > 0 {
                db.record_fast_deduped(upload_id, fast_deduped, &fast_rooms)?;
            }
            let (sums_saved, _) = finalize_import_summaries(&mut db, collected_sums)?;
            (db.finish_streaming_upload(upload_id)?, sums_saved)
        }
        Err(err) => {
            let _ = db.cancel_streaming_upload(upload_id, false);
            return Err(err);
        }
    };
    let elapsed_secs = t0.elapsed().as_secs_f64();
    let hps = if elapsed_secs > 0.0 {
        (receipt.hands_parsed as f64) / elapsed_secs
    } else {
        0.0
    };
    let db_size_bytes = dir_size_bytes(db_path);
    let db_size_mb = db_size_bytes as f64 / (1024.0 * 1024.0);
    let summary = db.stats_summary()?;
    let bytes_per_hand = if summary.total_hands > 0 {
        Some(db_size_bytes as f64 / summary.total_hands as f64)
    } else {
        None
    };
    let warnings = obs.warnings.into_inner().unwrap_or_default();
    let entry_errors = obs.entry_errors.into_inner().unwrap_or_default();

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "db": db_path.display().to_string(),
                "source": source_label,
                "store_raw_text": store_raw_text,
                "allin_ev": true,
                "threads": worker_threads,
                "chunks": chunk_idx,
                "elapsed_ms": elapsed_secs * 1000.0,
                "hands_per_sec": hps,
                "db_size_bytes": db_size_bytes,
                "db_size_mb": db_size_mb,
                "live_hands_total": summary.total_hands,
                "bytes_per_hand": bytes_per_hand,
                "summaries_imported": summaries_imported,
                "receipt": receipt,
                "warnings": warnings,
                "entry_errors": entry_errors,
            }))?
        );
    } else {
        let bph_str = bytes_per_hand
            .map(|v| format!("{v:.1} B/hand"))
            .unwrap_or_else(|| "--".to_string());
        println!(
            "Done upload #{}: parsed={} inserted={} deduped={} cards_merged={} quarantined={} | {:.2}s ({:.0} h/s) | DB={:.2} MB ({}, {} live hands)",
            receipt.upload_id,
            receipt.hands_parsed,
            receipt.hands_inserted,
            receipt.hands_deduped,
            receipt.cards_merged,
            receipt.hands_quarantined,
            elapsed_secs,
            hps,
            db_size_mb,
            bph_str,
            summary.total_hands
        );
        for msg in hidden_seat_warnings(&receipt.hidden_seats) {
            println!("  ! {msg}");
        }
    }
    if !entry_errors.is_empty() {
        return Err(anyhow::anyhow!(
            "import upload #{} completed with {} archive/file read error(s) (first: {})",
            receipt.upload_id,
            entry_errors.len(),
            entry_errors[0]
        ));
    }
    Ok(())
}

fn cmd_verify_money(
    paths: &[PathBuf],
    threads: usize,
    show_errors: usize,
    as_json: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let mut raw_blocks = Vec::new();
    let mut source_hints = Vec::new();
    let mut archive_entry_errors = 0u64;
    let mut sample_issues: Vec<serde_json::Value> = Vec::new();
    for p in paths {
        if !p.exists() {
            bail!("verify-money path not found: {}", p.display());
        }
        stream_hands_from_path_with_errors(
            p,
            None,
            |src, raw| {
                source_hints.push(pd_parsers::detect_source_ref_format_hint(&src));
                raw_blocks.push(raw);
            },
            |entry_name, err| {
                archive_entry_errors += 1;
                if sample_issues.len() < show_errors {
                    sample_issues.push(serde_json::json!({
                        "index": serde_json::Value::Null,
                        "stage": "archive",
                        "room": "archive",
                        "entry": entry_name,
                        "reason": err.to_string(),
                        "snippet": entry_name,
                    }));
                }
            },
        )
        .with_context(|| format!("streaming {}", p.display()))?;
    }
    let total = raw_blocks.len() as u64;
    let parsed = parse_hands_parallel(&raw_blocks, clamp_import_threads(Some(threads)));

    let mut verified_ok = 0u64;
    let mut parse_errors = 0u64;
    let mut chip_imbalances = 0u64;
    let mut other_quarantine = 0u64;
    let mut by_room: BTreeMap<String, u64> = BTreeMap::new();

    for (idx, ((raw_text, res), src_hint)) in raw_blocks
        .into_iter()
        .zip(parsed.into_iter())
        .zip(source_hints.into_iter().chain(std::iter::repeat(pd_parsers::SourceFormatHint::None)))
        .enumerate()
    {
        match res {
            Ok(mut raw_hand) => {
                pd_parsers::apply_source_hint_kind(src_hint, &mut raw_hand);
                let room = raw_hand.room.as_str().to_string();
                let hid = raw_hand.room_hand_id.clone();
                match canonicalize_and_verify(raw_hand, 0, 0) {
                    Ok(_) => {
                        verified_ok += 1;
                        *by_room.entry(room).or_insert(0) += 1;
                    }
                    Err(reason) => {
                        match &reason {
                            QuarantineReason::ChipImbalance { .. } => chip_imbalances += 1,
                            _ => other_quarantine += 1,
                        }
                        if sample_issues.len() < show_errors {
                            sample_issues.push(serde_json::json!({
                                "index": idx,
                                "stage": "canonicalize",
                                "room": room,
                                "hand_id": hid,
                                "reason": reason.to_string(),
                                "snippet": raw_text.lines().take(3).collect::<Vec<_>>().join(" | "),
                            }));
                        }
                    }
                }
            }
            Err(reason) => {
                match &reason {
                    QuarantineReason::ChipImbalance { .. } => chip_imbalances += 1,
                    _ => parse_errors += 1,
                }
                if sample_issues.len() < show_errors {
                    sample_issues.push(serde_json::json!({
                        "index": idx,
                        "stage": "parse",
                        "room": pd_parsers::detect_room_hint(&raw_text),
                        "reason": reason.to_string(),
                        "snippet": raw_text.lines().take(3).collect::<Vec<_>>().join(" | "),
                    }));
                }
            }
        }
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let hps = if elapsed > 0.0 {
        (total as f64) / elapsed
    } else {
        0.0
    };

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "total_hands": total,
                "verified_ok": verified_ok,
                "parse_errors": parse_errors,
                "chip_imbalances": chip_imbalances,
                "other_quarantine": other_quarantine,
                "archive_entry_errors": archive_entry_errors,
                "by_room": by_room,
                "duration_ms": elapsed * 1000.0,
                "hands_per_sec": hps,
                "sample_issues": sample_issues,
            }))?
        );
    } else {
        println!(
            "Verified {verified_ok}/{total} hands ({:.1} ms, {:.0} h/s) | chip_imbalances={chip_imbalances} parse_errors={parse_errors} other={other_quarantine} archive_entry_errors={archive_entry_errors}",
            elapsed * 1000.0,
            hps
        );
        for (room, cnt) in &by_room {
            println!("  {room:<12} {cnt}");
        }
        for issue in &sample_issues {
            println!(
                "  ISSUE #{}: [{}] {}",
                issue["index"], issue["room"], issue["reason"]
            );
        }
    }
    if archive_entry_errors > 0 {
        bail!("verify-money encountered {archive_entry_errors} archive entry error(s)");
    }
    Ok(())
}

fn resolve_cli_antifraud_profile(spec: &str) -> Result<AntiFraudProfile> {
    let trimmed = spec.trim();
    if trimmed.eq_ignore_ascii_case("pd-core-screen") {
        bail!(
            "synthetic profile 'pd-core-screen' has been removed; pass a real JSON profile ID or path"
        );
    }
    let as_path = Path::new(trimmed);
    if as_path.is_file() {
        return AntiFraudProfile::load_file(as_path)
            .with_context(|| format!("failed to load AntiFraud JSON profile {}", as_path.display()));
    }
    let discovered = discover_real_antifraud_profiles(&[]);
    if let Some(found) = discovered.into_iter().find(|d| {
        d.profile.id.eq_ignore_ascii_case(trimmed)
            || d.source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case(trimmed))
    }) {
        return Ok(found.profile);
    }
    Ok(load_or_builtin_profile(trimmed)?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Import {
            db,
            paths,
            no_raw,
            threads,
            json,
        } => cmd_import(&db, &paths, no_raw, threads, json),

        Commands::Info { db, json } => {
            let db_h = Database::open_read_only(&db)?;
            let sum = db_h.stats_summary()?;
            let sig = db_h.db_snapshot_sig();
            let bph = if sum.total_hands > 0 {
                Some(sum.disk_bytes as f64 / sum.total_hands as f64)
            } else {
                None
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "summary": sum,
                        "bytes_per_hand": bph,
                        "db_snapshot_sig": sig,
                    }))?
                );
            } else {
                let bph_str = bph
                    .map(|v| format!("{v:.1} B/hand"))
                    .unwrap_or_else(|| "--".to_string());
                println!("Database: {}", sum.path);
                println!("  Snapshot Sig:     {sig}");
                println!(
                    "  Live Hands:       {} (tombstoned: {})",
                    sum.total_hands, sum.tombstoned_hands
                );
                println!("  Events:           {}", sum.total_events);
                println!("  Player-Hands:     {}", sum.total_player_hands);
                println!("  Unique Players:   {}", sum.unique_players);
                println!("  Active Segments:  {}", sum.active_segments);
                println!(
                    "  Uploads:          {} (tombstoned: {})",
                    sum.uploads_count, sum.tombstoned_uploads_count
                );
                println!("  Quarantined:      {}", sum.quarantined_hands);
                println!("  Card Overlays:    {}", sum.card_overlays_live);
                println!(
                    "  Disk Size:        {:.2} MB ({bph_str})",
                    sum.disk_bytes as f64 / (1024.0 * 1024.0)
                );
            }
            Ok(())
        }

        Commands::Players {
            db,
            room,
            query,
            limit,
            offset,
            json,
        } => {
            let db_h = Database::open_read_only(&db)?;
            let room_opt = parse_room_opt(room.as_deref())?;
            let (rows, summary_dirty, ev_backfill_pending) =
                collect_players_rows(&db_h, room_opt, query.as_deref(), limit, offset)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                if summary_dirty {
                    eprintln!(
                        "note: player_summary is dirty/outdated; showing live hand counts without cached stats"
                    );
                } else if ev_backfill_pending {
                    eprintln!(
                        "note: EV overlay backfill pending; withholding stale ev_net_bb until backfill completes"
                    );
                }
                println!(
                    "{:<8} {:<12} {:<24} {:>10} {:>8} {:>8} {:>10}",
                    "ID", "Room", "Player", "Hands", "VPIP%", "PFR%", "bb/100"
                );
                for r in &rows {
                    let vpip_s = r["vpip_pct"]
                        .as_f64()
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_else(|| "--".to_string());
                    let pfr_s = r["pfr_pct"]
                        .as_f64()
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_else(|| "--".to_string());
                    let bb100_s = r["bb_per_100"]
                        .as_f64()
                        .map(|v| format!("{v:+.2}"))
                        .unwrap_or_else(|| "--".to_string());
                    println!(
                        "{:<8} {:<12} {:<24} {:>10} {:>8} {:>8} {:>10}",
                        r["player_id"],
                        r["room"].as_str().unwrap_or(""),
                        r["name"].as_str().unwrap_or(""),
                        r["hands"],
                        vpip_s,
                        pfr_s,
                        bb100_s
                    );
                }
            }
            Ok(())
        }

        Commands::Hand {
            db,
            uid,
            plain: _,
            raw,
            json,
        } => {
            let db_h = Database::open_read_only(&db)?;
            let Some(stored) = db_h.get_hand_by_uid(uid)? else {
                bail!("hand_uid {uid} not found or tombstoned");
            };
            let has_raw_text = !stored.raw_text.is_empty();
            if raw {
                if has_raw_text {
                    println!("{}", stored.raw_text);
                } else {
                    eprintln!(
                        "Note: raw hand text was not stored for hand #{uid} (imported with --no-raw). Use --plain for H2N plain hand view."
                    );
                }
            } else if json {
                println!("{}", serde_json::to_string_pretty(&build_hand_json_value(&db_h, &stored))?);
            } else {
                print!("{}", format_plain_hand(&db_h, &stored));
            }
            Ok(())
        }

        Commands::Rollback {
            db,
            upload_id,
            json,
        } => {
            ensure_existing_pddb(&db)?;
            let mut db_h = Database::open_or_create(&db)?;
            let updated = db_h.rollback_upload(upload_id)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "upload_id": upload_id,
                        "rolled_back": updated,
                    }))?
                );
            } else if updated {
                println!("Upload #{upload_id} tombstoned (O(1) rollback complete).");
            } else {
                println!("Upload #{upload_id} was not found or already tombstoned.");
            }
            Ok(())
        }

        Commands::Compact { db, json } => {
            ensure_existing_pddb(&db)?;
            let mut db_h = Database::open_or_create(&db)?;
            let rep = db_h.compact_segments()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "Compacted segments {} -> {} | hands_kept={} hands_purged={} overlays_kept={} overlays_purged={}",
                    rep.segments_before,
                    rep.segments_after,
                    rep.hands_kept,
                    rep.hands_purged,
                    rep.overlays_kept,
                    rep.overlays_purged
                );
            }
            Ok(())
        }

        Commands::BackfillFormats { db, json } => {
            ensure_existing_pddb(&db)?;
            let mut db_h = Database::open_or_create(&db)?;
            let t_rep = db_h.backfill_tournament_hashes()?;
            let h_rep = db_h.backfill_hand_headers_with_source(
                pd_parsers::tournament_meta::reclassify_raw_header_with_source,
            )?;
            let stored_sums = db_h.list_tournament_summaries()?;
            if !stored_sums.is_empty() {
                let _ = db_h.apply_tournament_summaries_to_segments(&stored_sums)?;
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "segments_scanned": h_rep.segments_scanned,
                        "segments_written": h_rep.segments_written,
                        "hands_updated": h_rep.hands_updated,
                        "hands_not_reclassifiable": h_rep.hands_not_reclassifiable,
                        "tourney_segments_written": t_rep.segments_written,
                        "tourney_hands_tagged": t_rep.hands_tagged,
                    }))?
                );
            } else {
                println!(
                    "Backfilled formats/buy-ins: segments={}/{} hands_updated={} | tourney_segments={} hands_tagged={}",
                    h_rep.segments_written,
                    h_rep.segments_scanned,
                    h_rep.hands_updated,
                    t_rep.segments_written,
                    t_rep.hands_tagged
                );
                if h_rep.hands_not_reclassifiable > 0 {
                    println!(
                        "Not reclassifiable: {} iPoker hand(s) (the stored raw text lacks the session header with the tournament code and buy-in); re-import them to refresh formats/buy-ins.",
                        h_rep.hands_not_reclassifiable
                    );
                }
            }
            Ok(())
        }

        Commands::VerifyMoney {
            paths,
            threads,
            show_errors,
            json,
        } => cmd_verify_money(&paths, threads, show_errors, json),

        Commands::Verify { db, json } => {
            ensure_existing_pddb(&db)?;
            let db_h = Database::open_read_only(&db)?;
            let rep = db_h.verify_restore_integrity()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "Verify {}: ok={} segments={} bound={} legacy_unbound={} raw_samples={} mismatches={} errors={}",
                    db.display(),
                    rep.ok,
                    rep.segments_checked,
                    rep.bound_segments,
                    rep.legacy_unbound_segments,
                    rep.raw_samples_checked,
                    rep.raw_name_mismatches.len(),
                    rep.errors.len()
                );
                for msg in &rep.warnings {
                    println!("  WARN: {msg}");
                }
                for msg in rep.errors.iter().chain(rep.raw_name_mismatches.iter()) {
                    println!("  ERROR: {msg}");
                }
            }
            if !rep.ok {
                bail!(
                    "database integrity verification failed: {} error(s), {} raw name mismatch(es)",
                    rep.errors.len(),
                    rep.raw_name_mismatches.len()
                );
            }
            Ok(())
        }

        Commands::Stats {
            db,
            player,
            room,
            format,
            min_buyin,
            max_buyin,
            unknown_buyin,
            stat_ids,
            config_path,
            popup_id,
            json,
        } => {
            let db_h = Database::open_read_only(&db)?;
            let room_opt = parse_room_opt(room.as_deref())?;
            let (pid, pname) = resolve_player_subject(&db_h, &player, room_opt)?;
            let reg = load_cli_stat_registry(config_path.as_deref(), popup_id)?;
            let filter = build_cli_query_filter(
                format.as_deref(),
                min_buyin,
                max_buyin,
                unknown_buyin,
            )?;

            let ids: Vec<String> = if let Some(csv) = stat_ids {
                csv.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(|raw| resolve_stat_id_in_registry(&reg, &raw).unwrap_or(raw))
                    .collect()
            } else {
                vec![
                    "HANDS",
                    "VPIP",
                    "PFR",
                    "RFI",
                    "WTSD",
                    "WSD",
                    "WWSF",
                    "BB_PER_100",
                    "EV_BB_PER_100",
                ]
                .into_iter()
                .map(String::from)
                .collect()
            };

            let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            let ev_backfill_pending = db_h.has_ev_overlay_backfill_pending();
            let t0 = Instant::now();
            let res = StatEngine::compute(
                &db_h,
                &reg,
                &Subject::player(pid),
                &filter,
                &id_refs,
            )?;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

            if json {
                let stats_json: std::collections::BTreeMap<String, serde_json::Value> = res
                    .iter()
                    .map(|(k, r)| (k.clone(), pd_stats::stat_result_to_api_json(r)))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "player_id": pid,
                        "player_name": pname,
                        "elapsed_ms": elapsed_ms,
                        "ev_backfill_pending": ev_backfill_pending,
                        "stats": stats_json,
                    }))?
                );
            } else {
                println!("Stats for {pname} (id={pid}) — computed in {elapsed_ms:.2} ms:");
                if ev_backfill_pending {
                    println!("Notice: EV backfill pending (run `compact` to finalize All-in EV); EV metrics are withheld.");
                }
                println!(
                    "{:<28} {:>10} {:>10} {:>10} {:>12}",
                    "Stat", "Value", "Actions", "Opps", "EV/Node(bb)"
                );
                for id in &ids {
                    if let Some(r) = res.get(id) {
                        let val_s = r.display_value(2);
                        let ev_s = if ev_backfill_pending || r.ev_pending {
                            "--".to_string()
                        } else if r.actions > 0 {
                            format!("{:+.2}", r.ev_from_node_bb_total / r.actions as f64)
                        } else {
                            "--".to_string()
                        };
                        println!(
                            "{:<28} {:>10} {:>10} {:>10} {:>12}",
                            id, val_s, r.actions, r.opps, ev_s
                        );
                    }
                }
            }
            Ok(())
        }

        Commands::Hands {
            db,
            player,
            room,
            format,
            min_buyin,
            max_buyin,
            unknown_buyin,
            stat,
            set,
            minus,
            config_path,
            popup_id,
            limit,
            offset,
            json,
        } => {
            let db_h = Database::open_read_only(&db)?;
            let room_opt = parse_room_opt(room.as_deref())?;
            let (pid, pname) = resolve_player_subject(&db_h, &player, room_opt)?;
            let reg = load_cli_stat_registry(config_path.as_deref(), popup_id)?;
            let filter = build_cli_query_filter(
                format.as_deref(),
                min_buyin,
                max_buyin,
                unknown_buyin,
            )?;
            let canonical_stat = resolve_stat_id_in_registry(&reg, &stat).unwrap_or(stat);
            let canonical_minus = minus
                .as_deref()
                .map(|m| resolve_stat_id_in_registry(&reg, m).unwrap_or_else(|| m.to_string()));
            let dd = query_stat_hands(
                &db_h,
                &reg,
                &Subject::player(pid),
                &filter,
                &canonical_stat,
                set.into(),
                canonical_minus.as_deref(),
                &DrilldownFilter::none(),
                limit,
                offset,
            )?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&pd_stats::hand_drilldown_result_to_api_json(&dd))?
                );
            } else {
                println!(
                    "Hands for {pname} | stat={} set={:?} minus={:?} | total={} (showing {}..{})",
                    dd.stat_id,
                    dd.set,
                    dd.minus_stat_id,
                    dd.total_count,
                    dd.offset,
                    dd.offset + dd.hands.len()
                );
                if dd.ev_pending {
                    println!("Notice: EV backfill pending; EV/Node(bb) values are withheld.");
                }
                println!(
                    "{:<12} {:<6} {:<10} {:>10} {:>12}",
                    "hand_uid", "Pos", "Action", "Net(bb)", "EV/Node(bb)"
                );
                for e in &dd.hands {
                    let ev_str = if dd.ev_pending {
                        "--".to_string()
                    } else {
                        format!("{:+.2}", e.ev_from_node_bb)
                    };
                    println!(
                        "{:<12} {:<6} {:<10} {:>+10.2} {:>12}",
                        e.hand_uid,
                        e.position.as_str(),
                        e.action.map_or("--".to_string(), |a| format!("{a:?}")),
                        e.net_bb,
                        ev_str
                    );
                }
            }
            Ok(())
        }

        Commands::H2nScan { config_dir, json } => {
            let t0 = Instant::now();
            let cat = scan_h2n3_config(&config_dir)?;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if json {
                let popups: Vec<_> = cat
                    .list_popups()
                    .into_iter()
                    .map(|(id, name, locked, path)| {
                        serde_json::json!({
                            "id": id,
                            "name": name,
                            "locked": locked,
                            "path": path.display().to_string(),
                        })
                    })
                    .collect();
                let huds: Vec<_> = cat
                    .list_huds()
                    .into_iter()
                    .map(|(id, name, locked, path)| {
                        serde_json::json!({
                            "id": id,
                            "name": name,
                            "locked": locked,
                            "path": path.display().to_string(),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "root_dir": cat.root_dir.display().to_string(),
                        "scan_ms": ms,
                        "stats": cat.stats,
                        "popups": popups,
                        "huds": huds,
                        "failures": cat.failures,
                    }))?
                );
            } else {
                println!(
                    "H2N3 Config Scan ({:.1} ms): files={} popups={} huds={} filters={} expressions={} aliases={} failures={}",
                    ms,
                    cat.stats.total_files_seen,
                    cat.stats.popup_profiles,
                    cat.stats.hud_profiles,
                    cat.stats.filter_files,
                    cat.stats.expression_files,
                    cat.stats.aliases,
                    cat.stats.failures
                );
                for (id, name, locked, _) in cat.list_popups() {
                    let lock_tag = if locked { " [LOCKED]" } else { "" };
                    println!("  POPUP {id:>11}  {name}{lock_tag}");
                }
            }
            Ok(())
        }

        Commands::H2nImport {
            config_dir,
            popup_name_or_all,
            config_path,
            json,
        } => {
            let cfg_sqlite = resolve_config_sqlite_path(config_path.as_deref());
            let mut store = GlobalConfigStore::open_or_create(&cfg_sqlite)?;
            let cat = scan_h2n3_config(&config_dir)?;
            let targets: Vec<String> = if popup_name_or_all.eq_ignore_ascii_case("all")
                || popup_name_or_all == "*"
            {
                cat.popups
                    .iter()
                    .map(|e| e.profile.header.id.to_string())
                    .collect()
            } else {
                vec![popup_name_or_all]
            };

            let mut imported = Vec::new();
            for t in targets {
                let popup = import_popup_from_config(&cat, &t)?;
                let layout_json = serde_json::to_string(&popup)?;
                let rec = store.upsert_popup(&popup.name, "h2n3", &layout_json, "{}")?;
                if !json {
                    println!(
                        "Imported popup #{}: '{}' -> {} (pages={}, filters={}, exprs={}, locked={})",
                        rec.popup_id,
                        rec.name,
                        cfg_sqlite.display(),
                        popup.pages.len(),
                        popup.filters.len(),
                        popup.expressions.len(),
                        popup.was_encrypted
                    );
                }
                imported.push(serde_json::json!({
                    "popup_id": rec.popup_id,
                    "name": rec.name,
                    "pages": popup.pages.len(),
                    "filters": popup.filters.len(),
                    "expressions": popup.expressions.len(),
                    "was_encrypted": popup.was_encrypted,
                }));
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "config_path": cfg_sqlite.display().to_string(),
                        "imported_count": imported.len(),
                        "imported": imported,
                    }))?
                );
            }
            Ok(())
        }

        Commands::Antifraud {
            db,
            profile,
            min_hands,
            room,
            save,
            json,
        } => {
            let room_opt = parse_room_opt(room.as_deref())?;
            let prof = resolve_cli_antifraud_profile(&profile)?;
            let opts = RunProfileOptions {
                min_hands,
                room_filter: room_opt,
                save_to_db: save,
                ..Default::default()
            };

            ensure_existing_pddb(&db)?;
            let mut db_h = if save {
                Database::open_or_create(&db)?
            } else {
                Database::open_read_only(&db)?
            };
            let report = run_profile(&db_h, &prof, None, &opts)?;
            let mut saved_run_id = None;
            if save {
                let rec = save_research_run(
                    &mut db_h,
                    &format!("AntiFraud: {}", report.profile_label),
                    "antifraud_run",
                    "pokerdesk-cli",
                    &report.profile_id,
                    &serde_json::json!({
                        "profile_id": report.profile_id,
                        "min_hands": report.min_hands,
                    }),
                    &report,
                )?;
                saved_run_id = Some(rec.run_id);
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "saved_run_id": saved_run_id,
                        "report": report,
                    }))?
                );
            } else {
                println!(
                    "AntiFraud Profile '{}' (min_hands={}): scanned={} eligible={} reduce={} passed_all={} vetoed={}",
                    report.profile_label,
                    report.min_hands,
                    report.players_scanned,
                    report.players_meeting_min_hands,
                    report.passed_reduce_count,
                    report.passed_all_layers_count,
                    report.vetoed_count
                );
                if let Some(rid) = saved_run_id {
                    println!("Saved to meta.sqlite::research_runs as run #{rid}");
                }
                println!(
                    "{:<22} {:<10} {:>8} {:>6} {:<38} {}",
                    "Player", "Room", "Hands", "Pass", "Why", "Mark"
                );
                for row in report.rows.iter().take(50) {
                    println!(
                        "{:<22} {:<10} {:>8} {:>6} {:<38} {}",
                        row.player_name,
                        row.room,
                        row.hands,
                        if row.passed_all_layers { "YES" } else { "no" },
                        row.why,
                        row.human_mark.as_deref().unwrap_or("--")
                    );
                }
            }
            Ok(())
        }

        Commands::ScriptRun {
            db,
            script,
            dll,
            script_args,
        } => {
            ensure_existing_pddb(&db)?;
            if !script.is_file() {
                bail!("script file not found: {}", script.display());
            }
            let db_abs = std::fs::canonicalize(&db).unwrap_or_else(|_| db.clone());
            let before_max_run = Database::open_read_only(&db_abs)
                .ok()
                .and_then(|d| d.list_research_runs(None, 1, 0).ok())
                .and_then(|v| v.first().map(|r| r.run_id))
                .unwrap_or(0);

            let abs_dll = find_dll_near_exe(dll.as_deref())
                .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
            let mut py_paths = find_python_sdk_paths();
            if let Some(existing) = std::env::var_os("PYTHONPATH") {
                py_paths.extend(std::env::split_paths(&existing));
            }
            let joined_pythonpath = std::env::join_paths(py_paths).ok();

            let spawn_py = |exe_name: &str| {
                let mut cmd = Command::new(exe_name);
                cmd.arg(&script)
                    .args(&script_args)
                    .env("POKERDESK_DB", &db_abs);
                if let Some(ref d) = abs_dll {
                    cmd.env("POKERDESK_DLL", d);
                }
                if let Some(ref pp) = joined_pythonpath {
                    cmd.env("PYTHONPATH", pp);
                }
                cmd.status()
            };

            let status = match spawn_py("python") {
                Ok(st) => st,
                Err(e) if e.kind() == io::ErrorKind::NotFound => spawn_py("python3")
                    .with_context(|| {
                        format!("failed to launch python or python3 for {}", script.display())
                    })?,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to launch python for {}", script.display())
                    })
                }
            };
            if !status.success() {
                bail!("script exited with status {status}");
            }

            if let Ok(d) = Database::open_read_only(&db_abs) {
                if let Ok(runs) = d.list_research_runs(None, 20, 0) {
                    let new_runs: Vec<_> = runs
                        .into_iter()
                        .filter(|r| r.run_id > before_max_run)
                        .collect();
                    if !new_runs.is_empty() {
                        println!("New research_runs persisted to meta.sqlite:");
                        for r in new_runs {
                            println!("  run #{} [{}] {}", r.run_id, r.kind, r.title);
                        }
                    }
                }
            }
            Ok(())
        }

        Commands::Serve {
            db_dir,
            host,
            port,
            ui_dir,
            config_dir,
            dll,
        } => {
            let initial_db = db_dir.as_deref().and_then(resolve_initial_db_dir);
            let dll_path = find_dll_near_exe(dll.as_deref());
            let cfg = ServerConfig {
                host,
                port,
                initial_db,
                ui_dist_dir: Some(ui_dir),
                dll_path,
                ..Default::default()
            };
            if let Some(ref cdir) = config_dir {
                let cfg_path = resolve_config_sqlite_path(Some(cdir));
                start_server_with_config_path(cfg, cfg_path).await
            } else {
                start_server(cfg).await
            }
        }
    }
}

fn build_hand_json_value(db_h: &Database, stored: &StoredHand) -> serde_json::Value {
    let h = &stored.hand;
    let bb = h.bb_units.max(1) as f64;
    let has_raw_text = !stored.raw_text.is_empty();
    let ev_pending = db_h.has_ev_overlay_backfill_pending();
    let seats: Vec<_> = stored
        .players
        .iter()
        .map(|p| {
            let name = db_h
                .player_name(p.player_id)
                .map(|(_, n)| n.to_string())
                .unwrap_or_else(|| format!("player_{}", p.player_id));
            serde_json::json!({
                "player_id": p.player_id,
                "name": name,
                "seat_no": p.seat_no,
                "position": Position::from_u8(canonical_table_position(h, p)).as_str(),
                "net_bb": p.net_units as f64 / bb,
                "ev_net_bb": (!ev_pending).then_some(p.ev_net_units as f64 / bb),
                "ev_pending": ev_pending,
            })
        })
        .collect();
    let raw_val = if has_raw_text {
        serde_json::Value::String(stored.raw_text.clone())
    } else {
        serde_json::Value::Null
    };
    serde_json::json!({
        "hand_uid": h.hand_uid,
        "room": Room::from_u8(h.room_id).as_str(),
        "bb_units": h.bb_units,
        "n_players": h.n_players,
        "event_count": stored.events.len(),
        "ev_pending": ev_pending,
        "allin_ev_available": (h.flags & pd_model::hand_flags::HAS_ALLIN_EQUITY) != 0,
        "allin_ev_unavailable_reason": if (h.flags & pd_model::hand_flags::ALLIN_EV_CONFLICTING_POT) != 0 {
            serde_json::Value::String("conflicting_main_pot".to_string())
        } else if (h.flags & pd_model::hand_flags::ALLIN_EV_TOO_MANY_PLAYERS) != 0 {
            serde_json::Value::String("too_many_players".to_string())
        } else {
            serde_json::Value::Null
        },
        "seats": seats,
        "has_raw_text": has_raw_text,
        "raw_text": raw_val,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_required_subcommands() {
        let cases: &[&[&str]] = &[
            &["pokerdesk", "import", "db.pddb", "hands.txt", "more.zip"],
            &["pokerdesk", "import", "db.pddb", "hands.txt", "--no-raw", "--threads", "4"],
            &["pokerdesk", "info", "db.pddb"],
            &["pokerdesk", "players", "db.pddb", "--limit", "50"],
            &["pokerdesk", "hand", "db.pddb", "42", "--plain"],
            &["pokerdesk", "hand", "db.pddb", "42", "--raw"],
            &["pokerdesk", "hand", "db.pddb", "42", "--json"],
            &["pokerdesk", "rollback", "db.pddb", "3"],
            &["pokerdesk", "compact", "db.pddb"],
            &["pokerdesk", "backfill-formats", "db.pddb", "--json"],
            &["pokerdesk", "verify-money", "hands.txt"],
            &["pokerdesk", "verify", "db.pddb", "--json"],
            &["pokerdesk", "stats", "db.pddb", "--player", "Hero"],
            &[
                "pokerdesk",
                "stats",
                "db.pddb",
                "--player",
                "Hero",
                "--stat-ids",
                "HANDS,VPIP,PFR,RFI_BTN",
            ],
            &[
                "pokerdesk",
                "hands",
                "db.pddb",
                "--player",
                "Hero",
                "--stat",
                "CBET_FLOP",
                "--set",
                "act",
                "--minus",
                "FOLD_TO_XR_FLOP",
            ],
            &["pokerdesk", "h2n-scan", "C:\\Program Files\\Hand2Note\\Config"],
            &["pokerdesk", "h2n-import", "C:\\Config", "all"],
            &["pokerdesk", "antifraud", "db.pddb", "--profile", "wpn-mtt-v2"],
            &["pokerdesk", "script-run", "db.pddb", "script.py"],
            &["pokerdesk", "serve", "db.pddb", "--port", "8787", "--ui-dir", "ui/dist"],
            &["pokerdesk", "serve", "--port", "8787", "--config-dir", "C:\\Temp\\cfg"],
        ];
        for argv in cases {
            Cli::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("failed to parse {:?}: {e}", argv));
        }

        // Verify --no-ev was removed (All-in EV is ALWAYS ON)
        assert!(
            Cli::try_parse_from(["pokerdesk", "import", "db.pddb", "hands.txt", "--no-ev"]).is_err(),
            "--no-ev flag MUST NOT exist; All-in EV is always ON"
        );
        // Verify --pack was removed (no opinionated 888/hud102 packs on CLI)
        assert!(
            Cli::try_parse_from(["pokerdesk", "stats", "db.pddb", "--player", "Hero", "--pack", "888"]).is_err(),
            "--pack flag MUST NOT exist"
        );
    }

    #[test]
    fn cli_hand_json_exposes_allin_ev_available_and_reason() {
        let dir = std::env::temp_dir().join(format!("pd_cli_hand_json_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_dir = dir.join("cli.pddb");

        let raw_ok = "\
PokerStars Hand #661001: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC
Table 'CliHand' 6-max Seat #1 is the button
Seat 1: Alpha ($20.00 in chips)
Seat 2: Bravo ($20.00 in chips)
Alpha: posts small blind $0.50
Bravo: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Alpha [As Ah]
Dealt to Bravo [Kd Kc]
Alpha: raises $19.50 to $20.00 and is all-in
Bravo: calls $19.00 and is all-in
*** FLOP *** [2c 7d 9h]
*** TURN *** [Jc]
*** RIVER *** [4s]
Alpha collected $40.00 from pot
*** SUMMARY ***
Total pot $40.00 | Rake $0
";
        let mut ch_ok = canonicalize_and_verify(pd_parsers::parse_hand_auto(raw_ok).unwrap(), 1, 1).unwrap();
        let ev_ok = pd_equity::compute_allin_ev(&mut ch_ok);
        assert!(ev_ok.applied);

        let mut ch_conf = canonicalize_and_verify(
            pd_parsers::parse_hand_auto(&raw_ok.replace("661001", "661002")).unwrap(),
            2,
            1,
        )
        .unwrap();
        ch_conf.raw_text = "*** SUMMARY ***\nTotal pot $40.00 | Main pot $5.00. Side pot $35.00.\n".to_string();
        let ev_conf = pd_equity::compute_allin_ev(&mut ch_conf);
        assert_eq!(ev_conf.method, pd_equity::EvMethod::ConflictingMainPot);

        let (uid_ok, uid_conf) = {
            let mut db = Database::open_or_create(&db_dir).unwrap();
            db.ingest_hands("cli.txt", vec![ch_ok, ch_conf], vec![]).unwrap();
            let hs = db.segments()[0].hands();
            (hs[0].hand_uid, hs[1].hand_uid)
        };
        let ro = Database::open_read_only(&db_dir).unwrap();
        let j_ok = build_hand_json_value(&ro, &ro.get_hand_by_uid(uid_ok).unwrap().unwrap());
        assert_eq!(j_ok["allin_ev_available"], true);
        assert_eq!(j_ok["allin_ev_unavailable_reason"], serde_json::Value::Null);

        let j_conf = build_hand_json_value(&ro, &ro.get_hand_by_uid(uid_conf).unwrap().unwrap());
        assert_eq!(j_conf["allin_ev_available"], false);
        assert_eq!(j_conf["allin_ev_unavailable_reason"], "conflicting_main_pot");
        drop(ro);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_resolve_player_subject_rejects_ambiguous_and_room_conflicts() {
        let dir = std::env::temp_dir().join(format!("pd_cli_b4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_dir = dir.join("b4.pddb");

        let mk_ps = |id: u64, seat1: &str, seat2: &str| {
            format!(
                "PokerStars Hand #{}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:{:02}:{:02} UTC\n\
                 Table 'B4' 6-max Seat #1 is the button\n\
                 Seat 1: {seat1} ($50.00 in chips)\n\
                 Seat 2: {seat2} ($50.00 in chips)\n\
                 {seat1}: posts small blind $0.50\n\
                 {seat2}: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {seat1} [As Ah]\n\
                 {seat1}: folds\n\
                 Uncalled bet ($0.50) returned to {seat2}\n\
                 {seat2} collected $1.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $1.00 | Rake $0\n",
                700_000 + id,
                (id / 60) % 60,
                id % 60
            )
        };
        let mk_gg = |id: u64, seat1: &str, seat2: &str| {
            format!(
                "Poker Hand #RC{}: Hold'em No Limit ($0.50/$1.00) - 2026/12/01 12:10:00\n\
                 Table 'RushAndCash' 6-max Seat #1 is the button\n\
                 Seat 1: {seat1} ($50 in chips)\n\
                 Seat 2: {seat2} ($50 in chips)\n\
                 {seat1}: posts small blind $0.50\n\
                 {seat2}: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {seat1} [Kd Kc]\n\
                 {seat1}: folds\n\
                 Uncalled bet ($0.50) returned to {seat2}\n\
                 {seat2} collected $1.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $1.00 | Rake $0\n",
                700_000 + id
            )
        };

        let (ps_same_id, tail_id) = {
            let mut db = Database::open_or_create(&db_dir).unwrap();
            let mut batch = Vec::new();
            batch.push(canonicalize_and_verify(pd_parsers::parse_hand_auto(&mk_ps(1, "SameNick", "FirstOpp")).unwrap(), 1, 1).unwrap());
            for i in 2..=125u64 {
                batch.push(canonicalize_and_verify(pd_parsers::parse_hand_auto(&mk_ps(i, &format!("Nick_{i:03}"), "FirstOpp")).unwrap(), i, 1).unwrap());
            }
            batch.push(canonicalize_and_verify(pd_parsers::parse_hand_auto(&mk_ps(126, "TailUniqueNick", "FirstOpp")).unwrap(), 126, 1).unwrap());
            db.ingest_hands("ps.txt", batch, vec![]).unwrap();
            db.ingest_hands(
                "gg.txt",
                vec![canonicalize_and_verify(pd_parsers::parse_hand_auto(&mk_gg(127, "SameNick", "GgOpp")).unwrap(), 127, 2).unwrap()],
                vec![],
            )
            .unwrap();
            (
                db.resolve_player_id(Room::PokerStars, "SameNick").unwrap().unwrap(),
                db.resolve_player_id(Room::PokerStars, "TailUniqueNick").unwrap().unwrap(),
            )
        };

        let ro = Database::open_read_only(&db_dir).unwrap();
        let err_ambig = resolve_player_subject(&ro, "SameNick", None).unwrap_err().to_string();
        assert!(err_ambig.contains("ambiguous"), "expected ambiguity error, got: {err_ambig}");

        let err_pid_room = resolve_player_subject(&ro, &ps_same_id.to_string(), Some(Room::GGPoker))
            .unwrap_err()
            .to_string();
        assert!(err_pid_room.contains("pokerstars") && err_pid_room.contains("ggpoker"), "unexpected err: {err_pid_room}");

        let ok_pid_room = resolve_player_subject(&ro, &ps_same_id.to_string(), Some(Room::PokerStars)).unwrap();
        assert_eq!(ok_pid_room, (ps_same_id, "SameNick".to_string()));

        let ok_name_room = resolve_player_subject(&ro, "SameNick", Some(Room::PokerStars)).unwrap();
        assert_eq!(ok_name_room, (ps_same_id, "SameNick".to_string()));

        // Regression: player at >100 lexicographical / insertion index is still found without LIMIT 100 cutoff
        let ok_tail = resolve_player_subject(&ro, "TailUniqueNick", None).unwrap();
        assert_eq!(ok_tail, (tail_id, "TailUniqueNick".to_string()));

        drop(ro);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r11_p2_02_03_players_respects_summary_dirty_and_propagates_csr_error() {
        let dir = std::env::temp_dir().join(format!(
            "pd_cli_r11_p2_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mk_ps = |id: u64, seat1: &str, seat2: &str| {
            format!(
                "PokerStars Hand #{id}: Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/01 12:00:00 UTC\n\
                 Table 'CliPlayersT' 6-max Seat #1 is the button\n\
                 Seat 1: {seat1} ($50.00 in chips)\n\
                 Seat 2: {seat2} ($50.00 in chips)\n\
                 {seat1}: posts small blind $0.50\n\
                 {seat2}: posts big blind $1.00\n\
                 *** HOLE CARDS ***\n\
                 Dealt to {seat1} [As Kh]\n\
                 {seat1}: raises $2.00 to $2.50\n\
                 {seat2}: folds\n\
                 Uncalled bet ($1.50) returned to {seat1}\n\
                 {seat1} collected $2.00 from pot\n\
                 *** SUMMARY ***\n\
                 Total pot $2.00 | Rake $0\n"
            )
        };

        // 1) Clean DB -> summary_dirty == false, cached stats populated
        let db_clean = dir.join("clean.pddb");
        let hero_pid = {
            let mut db = Database::open_or_create(&db_clean).unwrap();
            let ch1 = canonicalize_and_verify(
                pd_parsers::parse_hand_auto(&mk_ps(1, "CliHero", "CliVil")).unwrap(),
                1,
                1,
            )
            .unwrap();
            db.ingest_hands("clean.txt", vec![ch1], vec![]).unwrap();
            db.resolve_player_id(Room::PokerStars, "CliHero")
                .unwrap()
                .unwrap()
        };
        {
            let ro = Database::open_read_only(&db_clean).unwrap();
            let (rows, dirty, ev_pending) =
                collect_players_rows(&ro, None, Some("CliHero"), 50, 0).unwrap();
            assert!(!dirty);
            assert!(!ev_pending);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["summary_dirty"], false);
            assert_eq!(rows[0]["ev_backfill_pending"], false);
            assert_eq!(rows[0]["hands"], 1);
            assert!(rows[0]["vpip_pct"].is_f64());
            assert!(rows[0]["bb_per_100"].is_f64());
            assert!(rows[0]["ev_net_bb"].is_f64());
        }

        // 1b) Clean summary with ev_overlay_backfill_pending=true -> keep O(1) hands/vpip/pfr/net_bb/bb_per_100,
        //     withhold ev_net_bb (null) and report ev_backfill_pending=true!
        {
            let mf_path = db_clean.join("manifest.json");
            let mut mf: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&mf_path).unwrap()).unwrap();
            mf["ev_overlay_backfill_pending"] = serde_json::Value::Bool(true);
            std::fs::write(&mf_path, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
            let ro = Database::open_read_only(&db_clean).unwrap();
            let (rows, dirty, ev_pending) =
                collect_players_rows(&ro, None, Some("CliHero"), 50, 0).unwrap();
            assert!(!dirty);
            assert!(ev_pending);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["summary_dirty"], false);
            assert_eq!(rows[0]["ev_backfill_pending"], true);
            assert_eq!(rows[0]["hands"], 1);
            assert!(rows[0]["vpip_pct"].is_f64());
            assert!(rows[0]["pfr_pct"].is_f64());
            assert!(rows[0]["net_bb"].is_f64());
            assert!(rows[0]["bb_per_100"].is_f64());
            assert!(rows[0]["ev_net_bb"].is_null());

            mf["ev_overlay_backfill_pending"] = serde_json::Value::Bool(false);
            std::fs::write(&mf_path, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        }

        // 2) Dirty summary (stale player_summary=11 hands vs live CSR=1 hand, summary_dirty=true in manifest.json)
        //    -> withhold stale stats, emit null stats, summary_dirty=true, and live hand count=1
        {
            let mut db = Database::open_or_create(&db_clean).unwrap();
            db.debug_force_summary_dirty_delta(hero_pid, 10).unwrap();
        }
        {
            let mf_path = db_clean.join("manifest.json");
            let mut mf: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&mf_path).unwrap()).unwrap();
            mf["summary_dirty"] = serde_json::Value::Bool(true);
            std::fs::write(&mf_path, serde_json::to_vec_pretty(&mf).unwrap()).unwrap();
        }
        {
            let ro = Database::open_read_only(&db_clean).unwrap();
            let (rows, dirty, _) = collect_players_rows(&ro, None, Some("CliHero"), 50, 0).unwrap();
            assert!(dirty);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["summary_dirty"], true);
            assert_eq!(rows[0]["hands"], 1);
            assert!(rows[0]["vpip_pct"].is_null());
            assert!(rows[0]["pfr_pct"].is_null());
            assert!(rows[0]["net_bb"].is_null());
            assert!(rows[0]["ev_net_bb"].is_null());
            assert!(rows[0]["bb_per_100"].is_null());
        }

        // 3) Dirty DB + corrupt CSR count=0 on segment 0 -> must return Err instead of silent hands=0
        {
            let mut seg_dirs: Vec<_> = std::fs::read_dir(db_clean.join("segments"))
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.join("hands.bin").is_file())
                .collect();
            seg_dirs.sort();
            let idx_path = seg_dirs[0].join("player_csr.idx");
            let mut bytes = std::fs::read(&idx_path).unwrap();
            let sz = std::mem::size_of::<pd_model::PlayerCsrEntry>();
            assert_eq!(sz, 24);
            let pid_le = hero_pid.to_le_bytes();
            let mut patched = false;
            for chunk in bytes.chunks_exact_mut(sz) {
                if chunk[..8] == pid_le {
                    chunk[16..20].fill(0);
                    patched = true;
                    break;
                }
            }
            assert!(patched);
            std::fs::write(&idx_path, bytes).unwrap();
        }
        {
            let ro = Database::open_read_only(&db_clean).unwrap();
            let err = collect_players_rows(&ro, None, Some("CliHero"), 50, 0).unwrap_err();
            assert!(
                !err.to_string().is_empty(),
                "corrupt CSR on dirty CLI players path must propagate error"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn collect_players_rows(
    db_h: &Database,
    room_opt: Option<Room>,
    query: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<(Vec<serde_json::Value>, bool, bool)> {
    let summary_dirty = db_h.is_summary_dirty();
    let ev_backfill_pending = db_h.has_ev_overlay_backfill_pending();
    let page = if summary_dirty {
        None
    } else {
        Some(db_h.query_player_summaries(&PlayerSummaryQuery {
            room_id: room_opt.map(|r| r as u8),
            name_contains: query,
            min_hands: None,
            sort_by: "hands",
            limit,
            offset,
        })?)
    };

    if let Some(page) = page {
        if page.total > 0 || db_h.stats_summary()?.total_hands == 0 {
            let rows = page
                .rows
                .into_iter()
                .map(|r| {
                    let s = &r.summary;
                    let vpip_pct = if s.vpip_opps > 0 {
                        Some((s.vpip_count as f64) * 100.0 / (s.vpip_opps as f64))
                    } else {
                        None
                    };
                    let pfr_pct = if s.vpip_opps > 0 {
                        Some((s.pfr_count as f64) * 100.0 / (s.vpip_opps as f64))
                    } else {
                        None
                    };
                    let bb_per_100 = if s.hands > 0 {
                        Some(s.net_bb_sum * 100.0 / (s.hands as f64))
                    } else {
                        None
                    };
                    let ev_net_bb = (!ev_backfill_pending).then_some(s.ev_bb_sum);
                    serde_json::json!({
                        "player_id": s.player_id,
                        "room": Room::from_u8(r.room_id).as_str(),
                        "name": r.name,
                        "hands": s.hands,
                        "vpip_pct": vpip_pct,
                        "pfr_pct": pfr_pct,
                        "net_bb": s.net_bb_sum,
                        "ev_net_bb": ev_net_bb,
                        "bb_per_100": bb_per_100,
                        "summary_dirty": false,
                        "ev_backfill_pending": ev_backfill_pending,
                    })
                })
                .collect();
            return Ok((rows, false, ev_backfill_pending));
        }
    }

    // Fallback for dirty summaries or legacy read-only v1 databases without player_summary rows
    let list = db_h.list_players(room_opt, query, limit, offset)?;
    let mut rows = Vec::with_capacity(list.len());
    for p in list {
        let hc = db_h.try_player_hand_count(p.player_id)?;
        rows.push(serde_json::json!({
            "player_id": p.player_id,
            "room": Room::from_u8(p.room_id).as_str(),
            "name": p.name,
            "hands": hc,
            "vpip_pct": serde_json::Value::Null,
            "pfr_pct": serde_json::Value::Null,
            "net_bb": serde_json::Value::Null,
            "ev_net_bb": serde_json::Value::Null,
            "bb_per_100": serde_json::Value::Null,
            "summary_dirty": summary_dirty,
            "ev_backfill_pending": ev_backfill_pending,
        }));
    }
    Ok((rows, summary_dirty, ev_backfill_pending))
}
