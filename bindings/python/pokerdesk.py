"""PokerDesk Python SDK — thin ctypes wrapper over `pokerdesk.dll` / `libpokerdesk.so`.

Reads segmented `.pddb` databases directly at native Rust/mmap speed (zero raw-text parsing),
supports zero-copy batched `HandRec`/`EventV2Rec`/`PlayerHandRec` iteration, Stat VM, Cell Inspector,
AntiFraud, Dynamic Cohorts, H2N3 Config import, and saves custom research runs straight into
`meta.sqlite::research_runs` so results appear immediately in the PokerDesk UI.

Honesty rules enforced throughout:
- No medians anywhere (strictly count `n`, `sum`, arithmetic `mean`, `min`, `max`, `std_dev`).
- Missing / zero-sample metrics remain `None` (rendered `"--"`), never `0`.
"""

from __future__ import annotations

import contextlib
import ctypes
import hashlib
import itertools
import json
import math
import os
import queue
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, Iterator, List, Optional, Sequence, Tuple


# =============================================================================
# Exact #[repr(C)] Binary Mirrors of `pd-model` & `pd-ffi` Records
# =============================================================================

UNIT_SCALE = 10_000
EV_NET_UNITS_PENDING = -(1 << 63)
PF_FLAG_EV_PENDING = 1 << 36


class HandRec(ctypes.Structure):
    """Exact 136-byte mirror of `pd_model::HandRec`."""

    _fields_ = [
        ("hand_uid", ctypes.c_uint64),
        ("dedup_key", ctypes.c_uint64),
        ("timestamp_utc", ctypes.c_int64),
        ("sb_units", ctypes.c_int64),
        ("bb_units", ctypes.c_int64),
        ("ante_units", ctypes.c_int64),
        ("straddle_units", ctypes.c_int64),
        ("rake_units", ctypes.c_int64),
        ("splash_units", ctypes.c_int64),
        ("event_offset", ctypes.c_uint64),
        ("upload_id", ctypes.c_uint32),
        ("flags", ctypes.c_uint32),
        ("buyin_cents", ctypes.c_int32),
        ("bounty_pool_cents", ctypes.c_int32),
        ("event_count", ctypes.c_uint16),
        ("tournament_level", ctypes.c_int16),
        ("room_id", ctypes.c_uint8),
        ("game_type", ctypes.c_uint8),
        ("format", ctypes.c_uint8),
        ("currency", ctypes.c_uint8),
        ("table_max", ctypes.c_uint8),
        ("n_players", ctypes.c_uint8),
        ("button_seat", ctypes.c_uint8),
        ("num_boards", ctypes.c_uint8),
        ("board_lens", ctypes.c_uint8 * 3),
        ("buyin_currency", ctypes.c_uint8),
        ("boards", ctypes.c_uint8 * 15),
        ("_pad1", ctypes.c_uint8),
        ("board_texture_bits", ctypes.c_uint32),
        ("raw_entry_idx", ctypes.c_uint32),
    ]


class EventV2Rec(ctypes.Structure):
    """Exact 96-byte mirror of `pd_model::EventV2Rec`."""

    _fields_ = [
        ("actor_seat", ctypes.c_uint8),
        ("street", ctypes.c_uint8),
        ("action", ctypes.c_uint8),
        ("action_num_on_street", ctypes.c_uint8),
        ("active_players_with_chips", ctypes.c_uint8),
        ("players_in_pot", ctypes.c_uint8),
        ("aggressor_seat", ctypes.c_uint8),
        ("board_idx", ctypes.c_uint8),
        ("flags", ctypes.c_uint32),
        ("time_ms", ctypes.c_uint32),
        ("amount", ctypes.c_int64),
        ("total_street_bet", ctypes.c_int64),
        ("effective_amount", ctypes.c_int64),
        ("pot_before", ctypes.c_int64),
        ("street_initial_pot", ctypes.c_int64),
        ("prev_bet_increment", ctypes.c_int64),
        ("own_stack_before", ctypes.c_int64),
        ("eff_stack_at_decision", ctypes.c_int64),
        ("eff_stack_vpiped", ctypes.c_int64),
        ("actor_invested_before", ctypes.c_int64),
    ]


class PlayerHandRec(ctypes.Structure):
    """Exact 96-byte mirror of `pd_model::PlayerHandRec`."""

    _fields_ = [
        ("player_id", ctypes.c_uint64),
        ("hand_uid", ctypes.c_uint64),
        ("hand_local_idx", ctypes.c_uint32),
        ("upload_id", ctypes.c_uint32),
        ("starting_stack", ctypes.c_int64),
        ("bounty_units", ctypes.c_int64),
        ("net_units", ctypes.c_int64),
        ("ev_net_units", ctypes.c_int64),
        ("rake_units", ctypes.c_int64),
        ("splash_units", ctypes.c_int64),
        ("preflop_flags", ctypes.c_uint64),
        ("seat_idx", ctypes.c_uint8),
        ("seat_no", ctypes.c_uint8),
        ("position", ctypes.c_uint8),
        ("hole_len", ctypes.c_uint8),
        ("hole_cards", ctypes.c_uint8 * 6),
        ("flop_hand_class", ctypes.c_uint8),
        ("turn_hand_class", ctypes.c_uint8),
        ("river_hand_class", ctypes.c_uint8),
        ("_pad", ctypes.c_uint8 * 3),
    ]

    @property
    def ev_pending(self) -> bool:
        return (int(self.preflop_flags) & PF_FLAG_EV_PENDING) != 0 or int(self.ev_net_units) == EV_NET_UNITS_PENDING

    @property
    def ev_net_units_opt(self) -> Optional[int]:
        if self.ev_pending:
            return None
        return int(self.ev_net_units)


class PdPlayerHandBatchItem(ctypes.Structure):
    """Zero-copy batch item delivered by `pd_iter_player_hands`."""

    _fields_ = [
        ("hand", ctypes.POINTER(HandRec)),
        ("events", ctypes.POINTER(EventV2Rec)),
        ("event_count", ctypes.c_uint32),
        ("segment_id", ctypes.c_uint32),
        ("player", PlayerHandRec),
    ]


class PdHandBatchItem(ctypes.Structure):
    """Zero-copy whole-hand batch item delivered by `pd_iter_hands` (hand + all seated players + events)."""

    _fields_ = [
        ("hand", ctypes.POINTER(HandRec)),
        ("players", ctypes.POINTER(PlayerHandRec)),
        ("events", ctypes.POINTER(EventV2Rec)),
        ("player_count", ctypes.c_uint32),
        ("event_count", ctypes.c_uint32),
        ("segment_id", ctypes.c_uint32),
        ("_pad", ctypes.c_uint32),
    ]


class PdHandBatchItemV2(ctypes.Structure):
    """Zero-copy whole-hand batch item v2 delivered by `pd_iter_hands_filtered`."""

    _fields_ = [
        ("hand", ctypes.POINTER(HandRec)),
        ("players", ctypes.POINTER(PlayerHandRec)),
        ("events", ctypes.POINTER(EventV2Rec)),
        ("room_hand_id_num", ctypes.c_uint64),
        ("tournament_hash", ctypes.c_uint64),
        ("player_count", ctypes.c_uint32),
        ("event_count", ctypes.c_uint32),
        ("segment_id", ctypes.c_uint32),
        ("_pad", ctypes.c_uint32),
    ]


# ActionKind & Street constants matching `pd_model::event`
STREET_PREFLOP = 0
STREET_FLOP = 1
STREET_TURN = 2
STREET_RIVER = 3

ACTION_FOLD = 10
ACTION_CHECK = 11
ACTION_CALL = 12
ACTION_BET = 13
ACTION_RAISE = 14
ACTION_ALLIN = 15

# Position constants matching `pd_model::Position`
POS_UNK = 0
POS_SB = 1
POS_BB = 2
POS_UTG = 3
POS_UTG1 = 4
POS_UTG2 = 5
POS_LJ = 6
POS_HJ = 7
POS_CO = 8
POS_BTN = 9
POS_EP = 11

POSITION_NAMES: Dict[int, str] = {
    POS_UNK: "UNK",
    POS_SB: "SB",
    POS_BB: "BB",
    POS_UTG: "EP1",
    POS_UTG1: "EP2",
    POS_UTG2: "MP",
    POS_LJ: "LJ",
    POS_HJ: "HJ",
    POS_CO: "CO",
    POS_BTN: "BTN",
    POS_EP: "EP",
}

# Room constants matching `pd_model::Room`
ROOM_UNKNOWN = 0
ROOM_POKER888 = 1
ROOM_COINPOKER = 2
ROOM_POKERSTARS = 3
ROOM_GGPOKER = 4
ROOM_WPN = 5
ROOM_WINAMAX = 6
ROOM_IPOKER = 7
ROOM_WPT_GLOBAL = 8
ROOM_CHICO = 9
ROOM_CLUBGG = 10
ROOM_SUPREMA = 11
ROOM_CLAWPOKER = 12

# GameType constants matching `pd_model::GameType`
GAME_NLH = 0
GAME_PLO4 = 1
GAME_PLO5 = 2
GAME_PLO6 = 3
GAME_SHORT_DECK = 4

# GameFormat constants matching `pd_model::GameFormat`
FORMAT_CASH = 0
FORMAT_MTT = 1
FORMAT_PKO = 2
FORMAT_MYSTERY_BOUNTY = 3
FORMAT_BLAST_SPIN = 4
FORMAT_SNG = 5
FORMAT_SNAP_ZOOM = 6
FORMAT_ALL_IN_OR_FOLD = 7
FORMAT_SATELLITE = 8
FORMAT_FLIPOUT = 9
FORMAT_BATTLE_ROYALE = 10

# Currency constants matching `pd_model::Currency`
CURRENCY_CHIPS = 0
CURRENCY_USD = 1
CURRENCY_EUR = 2
CURRENCY_GBP = 3
CURRENCY_USDT = 4
CURRENCY_CNY = 5
CURRENCY_CAD = 6
CURRENCY_BRL = 7
CURRENCY_RUB = 8
CURRENCY_OTHER = 255

# EventV2Rec.flags bitflags matching `pd_model::ev_flags`
EV_FLAG_STRICT_ALLIN = 1 << 0
EV_FLAG_H2N_ALLIN_15BB = 1 << 1
EV_FLAG_EFFECTIVE_ALLIN = 1 << 2
EV_FLAG_INCOMPLETE_ALLIN = 1 << 3
EV_FLAG_RAISE_AVAIL = 1 << 4
EV_FLAG_RAISE_NONALLIN_AVAIL = 1 << 5
EV_FLAG_IS_IP_ALL = 1 << 6
EV_FLAG_IS_OOP_ALL = 1 << 7
EV_FLAG_REL_POS_FIRST = 1 << 8
EV_FLAG_REL_POS_MIDDLE = 1 << 9
EV_FLAG_REL_POS_LAST = 1 << 10
EV_FLAG_IS_PFA = 1 << 11
EV_FLAG_IS_FIRST_ACTOR_STREET = 1 << 12
EV_FLAG_IS_LAST_AGGR_STREET = 1 << 13
EV_FLAG_IS_VOLUNTARY = 1 << 14
EV_FLAG_IS_AGGRESSIVE = 1 << 15
EV_FLAG_FACING_ALLIN = 1 << 16
EV_FLAG_SYNTHESIZED_FOLD = 1 << 17
EV_FLAG_ALLIN_ON_POST = 1 << 18

# HandRec.flags bitflags matching `pd_model::hand_flags`
HAND_FLAG_HAS_RIT = 1 << 0
HAND_FLAG_HAS_TWO_BOARDS = 1 << 1
HAND_FLAG_HAS_STRADDLE = 1 << 2
HAND_FLAG_HAS_BOMB_POT = 1 << 3
HAND_FLAG_BUYIN_KNOWN = 1 << 13
HAND_FLAG_HAS_PKO = 1 << 4
HAND_FLAG_HAS_EXPOSED_CARDS = 1 << 5
HAND_FLAG_HAS_DEAD_SB = 1 << 6
HAND_FLAG_IS_HU_TABLE = 1 << 7
HAND_FLAG_HAS_SPLASH = 1 << 8
HAND_FLAG_HAS_CASHOUT = 1 << 9
HAND_FLAG_HAS_ALLIN_EQUITY = 1 << 10
HAND_FLAG_FIXED_SHORT_BB = 1 << 11
HAND_FLAG_HAS_TIMINGS = 1 << 12

# PlayerHandRec.pf_flags bitflags matching `pd_model::pf_flags`
PF_FLAG_VPIP = 1 << 0
PF_FLAG_PFR = 1 << 1
PF_FLAG_THREE_BET = 1 << 2
PF_FLAG_THREE_BET_OPP = 1 << 3
PF_FLAG_FOUR_BET = 1 << 4
PF_FLAG_FOUR_BET_OPP = 1 << 5
PF_FLAG_LIMP = 1 << 6
PF_FLAG_LIMP_OPP = 1 << 7
PF_FLAG_RFI = 1 << 8
PF_FLAG_RFI_OPP = 1 << 9
PF_FLAG_COLD_CALL = 1 << 10
PF_FLAG_SQUEEZE = 1 << 11
PF_FLAG_SAW_FLOP = 1 << 12
PF_FLAG_SAW_TURN = 1 << 13
PF_FLAG_SAW_RIVER = 1 << 14
PF_FLAG_WENT_TO_SD = 1 << 15
PF_FLAG_WON_AT_SD = 1 << 16
PF_FLAG_LOST_AT_SD = 1 << 17
PF_FLAG_WON_ANY_POT = 1 << 18
PF_FLAG_WWSF_WON = 1 << 19
PF_FLAG_BB_WALK = 1 << 20
PF_FLAG_SB_ON_BTN = 1 << 21
PF_FLAG_BB_ON_BTN = 1 << 22
PF_FLAG_DEAD_SB_HAND = 1 << 23
PF_FLAG_HU_TABLE = 1 << 24
PF_FLAG_HAD_ALLIN = 1 << 25
PF_FLAG_CBET_FLOP = 1 << 26
PF_FLAG_CBET_FLOP_OPP = 1 << 27
PF_FLAG_FOLD_TO_3BET = 1 << 28
PF_FLAG_FOLD_TO_3BET_OPP = 1 << 29
PF_FLAG_CALL_3BET = 1 << 30
PF_FLAG_FOLD_TO_CBET_FLOP = 1 << 31
PF_FLAG_FOLD_TO_CBET_FLOP_OPP = 1 << 32
PF_FLAG_HAS_HOLE_CARDS = 1 << 33
PF_FLAG_IS_HERO = 1 << 34
PF_FLAG_POSTED_STRADDLE = 1 << 35

BATCH_CB_TYPE = ctypes.CFUNCTYPE(
    ctypes.c_int,
    ctypes.POINTER(PdPlayerHandBatchItem),
    ctypes.c_size_t,
    ctypes.c_void_p,
)

HAND_BATCH_CB_TYPE = ctypes.CFUNCTYPE(
    ctypes.c_int,
    ctypes.POINTER(PdHandBatchItem),
    ctypes.c_size_t,
    ctypes.c_void_p,
)

HAND_BATCH_V2_CB_TYPE = ctypes.CFUNCTYPE(
    ctypes.c_int,
    ctypes.POINTER(PdHandBatchItemV2),
    ctypes.c_size_t,
    ctypes.c_void_p,
)


class PokerDeskError(RuntimeError):
    """Raised when a native `pokerdesk.dll` operation reports an error."""


def honest_summary(values: Iterable[float]) -> Dict[str, Any]:
    """Compute honest summary statistics (strictly NO medians: n, sum, mean, min, max, std_dev)."""
    n = 0
    total = 0.0
    mean = 0.0
    m2 = 0.0
    min_v = math.inf
    max_v = -math.inf
    for x in values:
        if x is None or not math.isfinite(x):
            continue
        n += 1
        total += x
        delta = x - mean
        mean += delta / n
        m2 += delta * (x - mean)
        if x < min_v:
            min_v = x
        if x > max_v:
            max_v = x
    if n == 0:
        return {
            "n": 0,
            "sum": 0.0,
            "mean": None,
            "min": None,
            "max": None,
            "std_dev": None,
        }
    return {
        "n": n,
        "sum": total,
        "mean": mean,
        "min": min_v,
        "max": max_v,
        "std_dev": math.sqrt(max(0.0, m2 / n)),
    }


def _default_lib_name() -> str:
    if sys.platform.startswith("win"):
        return "pokerdesk.dll"
    if sys.platform == "darwin":
        return "libpokerdesk.dylib"
    return "libpokerdesk.so"


def find_pokerdesk_dll(dll_path: Optional[str | Path] = None) -> Path:
    """Locate `pokerdesk.dll` / `libpokerdesk.so` via explicit arg, `POKERDESK_DLL`, or repo `target/`."""
    if dll_path is not None:
        p = Path(dll_path)
        if p.is_file():
            return p
        raise FileNotFoundError(f"PokerDesk native library not found at: {p}")

    env_path = os.environ.get("POKERDESK_DLL")
    if env_path:
        p = Path(env_path)
        if p.is_file():
            return p

    lib_name = _default_lib_name()
    here = Path(__file__).resolve().parent
    repo_root = here.parent.parent
    candidates = [
        repo_root / lib_name,
        repo_root / "dist" / lib_name,
        repo_root / "target" / "release" / lib_name,
        repo_root / "target" / "debug" / lib_name,
        Path.cwd() / lib_name,
        Path.cwd() / "target" / "release" / lib_name,
        Path.cwd() / "target" / "debug" / lib_name,
        here / lib_name,
    ]
    local_app = os.environ.get("LOCALAPPDATA")
    if local_app:
        candidates.append(Path(local_app) / "Programs" / "Bulochka-h5" / lib_name)
        candidates.append(Path(local_app) / "Programs" / "Hand2Note 5" / lib_name)
    for cand in candidates:
        if cand.is_file():
            return cand

    searched = ", ".join(str(c) for c in candidates)
    raise FileNotFoundError(
        f"Could not find {lib_name}. Build with `cargo build -p pd-ffi` or set POKERDESK_DLL. Searched: {searched}"
    )


def _bind_library(lib: ctypes.CDLL) -> ctypes.CDLL:
    c_p = ctypes.c_void_p
    c_cp = ctypes.c_char_p
    c_u32 = ctypes.c_uint32
    c_u64 = ctypes.c_uint64
    c_i32 = ctypes.c_int32
    c_i64 = ctypes.c_int64

    lib.pd_abi_version.argtypes = []
    lib.pd_abi_version.restype = c_u32

    lib.pd_last_error.argtypes = []
    lib.pd_last_error.restype = c_cp

    lib.pd_free_string.argtypes = [c_p]
    lib.pd_free_string.restype = None

    lib.pd_struct_sizes_json.argtypes = []
    lib.pd_struct_sizes_json.restype = c_p

    lib.pd_open_db.argtypes = [c_cp, c_i32]
    lib.pd_open_db.restype = c_p

    lib.pd_close_db.argtypes = [c_p]
    lib.pd_close_db.restype = None

    lib.pd_db_summary_json.argtypes = [c_p]
    lib.pd_db_summary_json.restype = c_p

    if hasattr(lib, "pd_db_identity_json"):
        lib.pd_db_identity_json.argtypes = [c_p]
        lib.pd_db_identity_json.restype = c_p

    lib.pd_list_players_json.argtypes = [c_p, c_i32, c_cp, c_u32, c_u32]
    lib.pd_list_players_json.restype = c_p

    lib.pd_import_path_json.argtypes = [c_p, c_cp, c_i32, c_u32]
    lib.pd_import_path_json.restype = c_p

    lib.pd_rollback_upload.argtypes = [c_p, c_u32]
    lib.pd_rollback_upload.restype = c_i32

    lib.pd_compact_db_json.argtypes = [c_p]
    lib.pd_compact_db_json.restype = c_p

    lib.pd_iter_player_hands.argtypes = [c_p, c_u64, c_u32, BATCH_CB_TYPE, c_p]
    lib.pd_iter_player_hands.restype = c_i64

    if hasattr(lib, "pd_iter_hands"):
        lib.pd_iter_hands.argtypes = [c_p, c_i32, c_u32, c_u32, HAND_BATCH_CB_TYPE, c_p]
        lib.pd_iter_hands.restype = c_i64

    if hasattr(lib, "pd_iter_hands_filtered"):
        lib.pd_iter_hands_filtered.argtypes = [
            c_p,
            c_u64,
            c_i32,
            c_u32,
            c_u32,
            HAND_BATCH_V2_CB_TYPE,
            c_p,
        ]
        lib.pd_iter_hands_filtered.restype = c_i64

    if hasattr(lib, "pd_iter_hands_sharded"):
        lib.pd_iter_hands_sharded.argtypes = [
            c_p,
            c_u64,
            c_i32,
            c_u32,
            c_u32,
            c_u32,
            c_u32,
            HAND_BATCH_V2_CB_TYPE,
            c_p,
        ]
        lib.pd_iter_hands_sharded.restype = c_i64

    lib.pd_eval_stats_json.argtypes = [c_p, c_cp]
    lib.pd_eval_stats_json.restype = c_p

    lib.pd_inspect_cell_json.argtypes = [c_p, c_cp]
    lib.pd_inspect_cell_json.restype = c_p

    lib.pd_get_hand_json.argtypes = [c_p, c_u64]
    lib.pd_get_hand_json.restype = c_p

    lib.pd_save_research_run_json.argtypes = [c_p, c_cp, c_cp, c_cp, c_cp, c_cp, c_cp]
    lib.pd_save_research_run_json.restype = c_p

    if hasattr(lib, "pd_save_research_run_in_folder_json"):
        lib.pd_save_research_run_in_folder_json.argtypes = [
            c_p,
            c_cp,
            c_cp,
            c_cp,
            c_cp,
            c_cp,
            c_cp,
            c_cp,
        ]
        lib.pd_save_research_run_in_folder_json.restype = c_p

    lib.pd_list_research_runs_json.argtypes = [c_p, c_cp, c_u32, c_u32]
    lib.pd_list_research_runs_json.restype = c_p

    lib.pd_scan_h2n_config_json.argtypes = [c_cp]
    lib.pd_scan_h2n_config_json.restype = c_p

    lib.pd_import_h2n_popup_json.argtypes = [c_p, c_cp, c_cp]
    lib.pd_import_h2n_popup_json.restype = c_p

    if hasattr(lib, "pd_import_h2n_popup_with_config_json"):
        lib.pd_import_h2n_popup_with_config_json.argtypes = [c_p, c_cp, c_cp, c_cp]
        lib.pd_import_h2n_popup_with_config_json.restype = c_p

    lib.pd_run_antifraud_json.argtypes = [c_p, c_cp]
    lib.pd_run_antifraud_json.restype = c_p

    lib.pd_player_portrait_json.argtypes = [c_p, c_u64, c_cp]
    lib.pd_player_portrait_json.restype = c_p

    lib.pd_compare_players_json.argtypes = [c_p, c_u64, c_u64, c_cp]
    lib.pd_compare_players_json.restype = c_p

    lib.pd_eval_dynamic_cohort_json.argtypes = [c_p, c_cp]
    lib.pd_eval_dynamic_cohort_json.restype = c_p

    lib.pd_detect_behavioral_json.argtypes = [c_p, c_cp, c_cp]
    lib.pd_detect_behavioral_json.restype = c_p

    if hasattr(lib, "pd_spin_blast_report_json"):
        lib.pd_spin_blast_report_json.argtypes = [c_p, c_u64, c_cp]
        lib.pd_spin_blast_report_json.restype = c_p

    for fn_name in (
        "pd_stats_catalog_json",
        "pd_list_custom_stats_json",
        "pd_save_custom_stat_json",
        "pd_delete_custom_stat_json",
        "pd_list_popups_json",
        "pd_get_popup_json",
        "pd_save_popup_json",
        "pd_add_stat_to_popup_json",
        "pd_delete_popup_json",
        "pd_list_aliases_json",
    ):
        if hasattr(lib, fn_name):
            fn = getattr(lib, fn_name)
            fn.argtypes = [c_cp]
            fn.restype = c_p

    if hasattr(lib, "pd_preview_stat_json"):
        lib.pd_preview_stat_json.argtypes = [c_p, c_cp]
        lib.pd_preview_stat_json.restype = c_p

    if hasattr(lib, "pd_resolve_alias_json"):
        lib.pd_resolve_alias_json.argtypes = [c_p, c_cp]
        lib.pd_resolve_alias_json.restype = c_p

    if hasattr(lib, "pd_canonical_position"):
        lib.pd_canonical_position.argtypes = [
            ctypes.c_uint8,
            ctypes.c_uint8,
            ctypes.c_uint64,
            ctypes.c_uint32,
        ]
        lib.pd_canonical_position.restype = ctypes.c_uint8

    return lib


_LOADED_LIBS: Dict[Path, ctypes.CDLL] = {}
_DEFAULT_CANON_POS_FN: Optional[Any] = None


def load_library(dll_path: Optional[str | Path] = None) -> ctypes.CDLL:
    resolved = find_pokerdesk_dll(dll_path).resolve()
    cached = _LOADED_LIBS.get(resolved)
    if cached is not None:
        return cached
    if sys.platform.startswith("win") and hasattr(os, "add_dll_directory"):
        # Ensure MinGW runtime directory (if present alongside or in PATH) can resolve cleanly.
        try:
            os.add_dll_directory(str(resolved.parent))
        except OSError:
            pass
    lib = _bind_library(ctypes.CDLL(str(resolved)))
    # Self-verify exact ABI struct sizes at load time
    sizes = _consume_json(lib, lib.pd_struct_sizes_json())
    assert sizes["hand_rec"] == ctypes.sizeof(HandRec), (
        f"HandRec ABI size mismatch: rust={sizes['hand_rec']} py={ctypes.sizeof(HandRec)}"
    )
    assert sizes["player_hand_rec"] == ctypes.sizeof(PlayerHandRec), (
        f"PlayerHandRec ABI size mismatch: rust={sizes['player_hand_rec']} py={ctypes.sizeof(PlayerHandRec)}"
    )
    assert sizes["event_v2_rec"] == ctypes.sizeof(EventV2Rec), (
        f"EventV2Rec ABI size mismatch: rust={sizes['event_v2_rec']} py={ctypes.sizeof(EventV2Rec)}"
    )
    assert sizes["batch_item"] == ctypes.sizeof(PdPlayerHandBatchItem), (
        f"BatchItem ABI size mismatch: rust={sizes['batch_item']} py={ctypes.sizeof(PdPlayerHandBatchItem)}"
    )
    if "hand_batch_item" in sizes:
        assert sizes["hand_batch_item"] == ctypes.sizeof(PdHandBatchItem), (
            f"HandBatchItem ABI size mismatch: rust={sizes['hand_batch_item']} py={ctypes.sizeof(PdHandBatchItem)}"
        )
    if "hand_batch_item_v2" in sizes:
        assert sizes["hand_batch_item_v2"] == ctypes.sizeof(PdHandBatchItemV2), (
            f"HandBatchItemV2 ABI size mismatch: rust={sizes['hand_batch_item_v2']} py={ctypes.sizeof(PdHandBatchItemV2)}"
        )
    _LOADED_LIBS[resolved] = lib
    return lib


def _c_utf8(s: str, field: str = "string") -> bytes:
    if not isinstance(s, str):
        raise TypeError(f"{field} must be str, got {type(s).__name__}")
    if "\x00" in s:
        raise ValueError(f"{field} contains embedded NUL byte")
    return s.encode("utf-8")


def _consume_json(lib: ctypes.CDLL, ptr: Any) -> Dict[str, Any]:
    if not ptr:
        err = lib.pd_last_error()
        msg = err.decode("utf-8", errors="replace") if err else "native FFI call returned NULL"
        raise PokerDeskError(msg)
    try:
        raw = ctypes.cast(ptr, ctypes.c_char_p).value
        if raw is None:
            raise PokerDeskError("native FFI returned empty string")
        data = json.loads(raw.decode("utf-8", errors="replace"))
    finally:
        lib.pd_free_string(ptr)
    if isinstance(data, dict) and data.get("ok") is False:
        raise PokerDeskError(str(data.get("error") or "unknown native error"))
    return data


def _validate_uint(name: str, val: Any, max_val: int) -> int:
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"{name} must be an integer, got {val!r}")
    if val < 0 or val > max_val:
        raise ValueError(f"{name} must be in 0..{max_val}, got {val!r}")
    return val


def _validate_non_empty_str(name: str, val: Any) -> str:
    if not isinstance(val, str) or not val.strip():
        raise ValueError(f"{name} must be a non-empty string, got {val!r}")
    return val


def _file_sha256_short(script_path: Optional[str | Path]) -> Tuple[str, str]:
    if not script_path:
        return "", ""
    p = Path(script_path)
    path_str = str(p)
    try:
        h = hashlib.sha256(p.read_bytes()).hexdigest()[:16]
    except OSError:
        h = hashlib.sha256(path_str.encode("utf-8")).hexdigest()[:16]
    return path_str, h


_ITER_SENTINEL = object()


class _AtomicFlag:
    """Lock-free boolean flag supporting `.set()` and `.is_set()` without locks or `Condition`."""

    __slots__ = ("_v",)

    def __init__(self) -> None:
        self._v = False

    def set(self) -> None:
        self._v = True

    def is_set(self) -> bool:
        return self._v


class PokerDesk:
    """High-performance Python interface to a local `.pddb` PokerDesk database."""

    def __init__(
        self,
        db_path: str | Path,
        *,
        read_only: Optional[bool] = None,
        dll_path: Optional[str | Path] = None,
        config_path: Optional[str | Path] = None,
    ) -> None:
        self._lib = load_library(dll_path)
        self.db_path = Path(db_path)
        if read_only is None:
            effective_ro = os.environ.get("POKERDESK_READ_ONLY", "").strip().lower() in (
                "1",
                "true",
                "yes",
            )
        else:
            effective_ro = bool(read_only)
        self.read_only = effective_ro
        self.config_path = Path(config_path) if config_path is not None else None
        handle = self._lib.pd_open_db(
            _c_utf8(str(self.db_path), "db_path"),
            1 if effective_ro else 0,
        )
        if not handle:
            err = self._lib.pd_last_error()
            msg = err.decode("utf-8", errors="replace") if err else "pd_open_db returned NULL"
            raise PokerDeskError(msg)
        self._handle_cond = threading.Condition()
        self._active_ops = 0
        self._close_ticket_gen = itertools.count(1)
        self._close_hint = False
        self._active_scans = 0
        self._active_iters: set[
            Tuple[_AtomicFlag, _AtomicFlag, "queue.Queue[Any]", threading.Thread]
        ] = set()
        self._handle = handle
        self._open_db_uuid = ""
        self._open_db_snapshot_sig = ""
        try:
            if hasattr(self._lib, "pd_db_identity_json"):
                ident = _consume_json(self._lib, self._lib.pd_db_identity_json(handle))
                self._open_db_uuid = str(ident.get("db_uuid") or "").strip()
                self._open_db_snapshot_sig = str(ident.get("db_snapshot_sig") or "").strip()
            else:
                summ = _consume_json(self._lib, self._lib.pd_db_summary_json(handle))
                self._open_db_snapshot_sig = str(summ.get("db_snapshot_sig") or "").strip()
        except BaseException:
            self._handle = None
            self._lib.pd_close_db(handle)
            raise

    def _stop_active_iterators(self) -> None:
        # Completely lock-free & Condition-free so interrupting close() at any
        # bytecode inside _stop_active_iterators() can never orphan a lock.
        while True:
            while True:
                try:
                    entries = list(self._active_iters)
                    break
                except RuntimeError:
                    continue
            if not entries:
                break
            for stop_ev, aborted_ev, _q, _t in entries:
                aborted_ev.set()
                stop_ev.set()
            cur = threading.current_thread()
            for entry in entries:
                t = entry[3]
                while t.is_alive() and t is not cur:
                    time.sleep(0.005)
                self._active_iters.discard(entry)

    def _require_no_active_iterators(self, op_name: str) -> None:
        with self._handle_cond:
            n_iters = len(self._active_iters)
            n_scans = self._active_scans
        if n_iters > 0 or n_scans > 0:
            raise PokerDeskError(
                f"{op_name}() cannot acquire database write lock while {n_iters} iter_player_hands() generator(s) and {n_scans} active raw scan(s) remain active; finish or close() them first"
            )

    def _has_outer_close_frame(self) -> bool:
        close_code = PokerDesk.close.__code__
        f = sys._getframe(2)
        while f is not None:
            if f.f_code is close_code and f.f_locals.get("self") is self:
                return True
            f = f.f_back
        return False

    def _has_earlier_close_ticket(self, my_ticket: int, cur_tid: int) -> bool:
        close_code = PokerDesk.close.__code__
        for tid, top in sys._current_frames().items():
            if tid == cur_tid:
                continue
            f = top
            while f is not None:
                if f.f_code is close_code and f.f_locals.get("self") is self:
                    tk = f.f_locals.get("_close_ticket")
                    if isinstance(tk, int) and tk < my_ticket:
                        return True
                f = f.f_back
        return False

    @property
    def _closing(self) -> bool:
        if not getattr(self, "_close_hint", False):
            return False
        close_code = PokerDesk.close.__code__
        for top in sys._current_frames().values():
            f = top
            while f is not None:
                if f.f_code is close_code and f.f_locals.get("self") is self:
                    if isinstance(f.f_locals.get("_close_ticket"), int):
                        return True
                f = f.f_back
        return False

    def close(self) -> None:
        _close_ticket = None
        if self._has_outer_close_frame():
            raise PokerDeskError(
                "Cannot recursively close PokerDesk database from the same thread"
            )
        ticket_gen = getattr(self, "_close_ticket_gen", None)
        cond = getattr(self, "_handle_cond", None)
        if ticket_gen is None or cond is None:
            handle = getattr(self, "_handle", None)
            if handle:
                self._lib.pd_close_db(handle)
                self._handle = None
            return
        self._close_hint = True
        _close_ticket = next(ticket_gen)
        cur_tid = threading.get_ident()
        while self._has_earlier_close_ticket(_close_ticket, cur_tid):
            time.sleep(0.005)
        if not self._handle:
            return
        self._stop_active_iterators()
        active_scans = self._active_scans
        if active_scans > 0:
            raise PokerDeskError(
                f"Cannot close PokerDesk database while {active_scans} raw scan(s) are active"
            )
        while self._active_ops > 0:
            time.sleep(0.005)
        handle = self._handle
        if handle:
            self._lib.pd_close_db(handle)
            self._handle = None

    def __enter__(self) -> "PokerDesk":
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass

    @contextlib.contextmanager
    def _use_handle(self) -> Iterator[Any]:
        with self._handle_cond:
            if self._closing or not self._handle:
                raise PokerDeskError("PokerDesk database handle is closed")
            h = self._handle
            self._active_ops += 1
        try:
            yield h
        finally:
            with self._handle_cond:
                self._active_ops -= 1
                if self._active_ops == 0:
                    self._handle_cond.notify_all()

    def _require_open(self) -> Any:
        with self._handle_cond:
            if self._closing or not self._handle:
                raise PokerDeskError("PokerDesk database handle is closed")
            return self._handle

    def _effective_config_path(self, config_path: Optional[str | Path]) -> Optional[str | Path]:
        return config_path if config_path is not None else self.config_path

    def _fill_subject_and_context(
        self,
        req: Dict[str, Any],
        *,
        player_id: Optional[int] = None,
        player_name: Optional[str] = None,
        room: Optional[str] = None,
        alias_name: Optional[str] = None,
        alias_id: Optional[int] = None,
        cohort_name: Optional[str] = None,
        query: Optional[Dict[str, Any]] = None,
        config_path: Optional[str | Path] = None,
        popup_id: Optional[int] = None,
        popup_name: Optional[str] = None,
    ) -> None:
        if player_id is not None:
            req["player_id"] = _validate_uint("player_id", player_id, 0xFFFF_FFFF_FFFF_FFFF)
        if player_name is not None:
            req["player_name"] = _validate_non_empty_str("player_name", player_name)
        if room is not None:
            req["room"] = _validate_non_empty_str("room", room)
        if alias_name is not None:
            req["alias_name"] = _validate_non_empty_str("alias_name", alias_name)
        if alias_id is not None:
            req["alias_id"] = _validate_uint("alias_id", alias_id, 0x7FFF_FFFF_FFFF_FFFF)
        if cohort_name is not None:
            req["cohort_name"] = _validate_non_empty_str("cohort_name", cohort_name)
        if query is not None:
            req["query"] = query
        eff_cfg = self._effective_config_path(config_path)
        if eff_cfg is not None:
            req["config_path"] = str(eff_cfg)
        if popup_id is not None:
            req["popup_id"] = _validate_uint("popup_id", popup_id, 0x7FFF_FFFF_FFFF_FFFF)
        if popup_name is not None:
            req["popup_name"] = _validate_non_empty_str("popup_name", popup_name)

    @property
    def abi_version(self) -> int:
        return int(self._lib.pd_abi_version())

    def canonical_position(
        self,
        raw_position: int,
        n_players: int,
        preflop_flags: int = 0,
        hand_flags: int = 0,
    ) -> int:
        """Resolve canonical table position code using this instance's loaded `pokerdesk.dll`."""
        raw_p = _validate_uint("raw_position", raw_position, 255)
        n_p = _validate_uint("n_players", n_players, 255)
        pf_f = _validate_uint("preflop_flags", preflop_flags, 0xFFFF_FFFF_FFFF_FFFF)
        h_f = _validate_uint("hand_flags", hand_flags, 0xFFFF_FFFF)
        fn = getattr(self, "_canon_pos_fn", None)
        if fn is None:
            if not hasattr(self._lib, "pd_canonical_position"):
                raise PokerDeskError(
                    "Loaded pokerdesk library does not export pd_canonical_position (rebuild pd-ffi)"
                )
            fn = self._lib.pd_canonical_position
            self._canon_pos_fn = fn
        return int(fn(raw_p, n_p, pf_f, h_f))

    def canonical_position_name(
        self,
        raw_position: int,
        n_players: int,
        preflop_flags: int = 0,
        hand_flags: int = 0,
    ) -> str:
        """Resolve canonical table position label (`EP`, `EP1`, `EP2`, `MP`, `LJ`, `HJ`, `CO`, `BTN`, `SB`, `BB`)."""
        code = self.canonical_position(raw_position, n_players, preflop_flags, hand_flags)
        return POSITION_NAMES.get(code, "UNK")

    def summary(self) -> Dict[str, Any]:
        with self._use_handle() as h:
            return _consume_json(self._lib, self._lib.pd_db_summary_json(h))

    def list_players(
        self,
        *,
        room_id: int = -1,
        query: Optional[str] = None,
        limit: int = 100,
        offset: int = 0,
    ) -> List[Dict[str, Any]]:
        if isinstance(room_id, bool) or not isinstance(room_id, int) or room_id < -1 or room_id > 255:
            raise ValueError(f"room_id must be in -1..255, got {room_id!r}")
        lim = _validate_uint("limit", limit, 0xFFFF_FFFF)
        off = _validate_uint("offset", offset, 0xFFFF_FFFF)
        q_bytes = _c_utf8(query, "query") if query else None
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_list_players_json(h, room_id, q_bytes, lim, off),
            )
            return list(res.get("players", []))

    def import_path(
        self,
        path: str | Path,
        *,
        compute_allin_ev: bool = True,
        threads: int = 4,
    ) -> Dict[str, Any]:
        th = _validate_uint("threads", threads, 0xFFFF_FFFF)
        with self._use_handle() as h:
            self._require_no_active_iterators("import_path")
            res = _consume_json(
                self._lib,
                self._lib.pd_import_path_json(
                    h,
                    _c_utf8(str(path), "path"),
                    1 if compute_allin_ev else 0,
                    th,
                ),
            )
            return dict(res["report"])

    def rollback_upload(self, upload_id: int) -> bool:
        uid = _validate_uint("upload_id", upload_id, 0xFFFF_FFFF)
        with self._use_handle() as h:
            self._require_no_active_iterators("rollback_upload")
            rc = int(self._lib.pd_rollback_upload(h, uid))
            if rc < 0:
                err = self._lib.pd_last_error()
                raise PokerDeskError(err.decode("utf-8", errors="replace") if err else "rollback failed")
            return rc == 1

    def compact(self) -> Dict[str, Any]:
        with self._use_handle() as h:
            self._require_no_active_iterators("compact")
            res = _consume_json(self._lib, self._lib.pd_compact_db_json(h))
            return dict(res["report"])

    def scan_player_hands_raw(
        self,
        player_id: int,
        on_batch: Callable[[Any, int], Optional[bool]],
        *,
        batch_size: int = 1024,
    ) -> int:
        """Zero-copy batched scan directly over `mmap` segment buffers.

        `player_id = 0` scans ALL live player-hands across the entire database.
        `on_batch(items_ptr, count)` receives a ctypes pointer to `PdPlayerHandBatchItem[count]`.
        Return truthy (`True` / non-zero) from `on_batch` to stop early.
        """
        pid = _validate_uint("player_id", player_id, 0xFFFF_FFFF_FFFF_FFFF)
        bs = _validate_uint("batch_size", batch_size, 0xFFFF_FFFF)
        exc_box: List[BaseException] = []

        @BATCH_CB_TYPE
        def _trampoline(items_ptr: Any, count: int, _ud: Any) -> int:
            try:
                stop = on_batch(items_ptr, count)
                return 1 if stop else 0
            except BaseException as exc:  # pragma: no cover
                exc_box.append(exc)
                return 1

        with self._handle_cond:
            if self._closing or not self._handle:
                raise PokerDeskError("PokerDesk database handle is closed")
            h = self._handle
            self._active_scans += 1
            self._active_ops += 1
        try:
            visited = int(
                self._lib.pd_iter_player_hands(h, pid, bs, _trampoline, None)
            )
        finally:
            with self._handle_cond:
                self._active_scans -= 1
                self._active_ops -= 1
                self._handle_cond.notify_all()
        if exc_box:
            raise exc_box[0]
        if visited < 0:
            err = self._lib.pd_last_error()
            raise PokerDeskError(err.decode("utf-8", errors="replace") if err else "pd_iter_player_hands failed")
        return visited

    def scan_hands_raw(
        self,
        on_batch: Callable[[Any, int], Optional[bool]],
        *,
        game_type: int = -1,
        min_players: int = 0,
        batch_size: int = 256,
        player_id: int = 0,
        shard_index: int = 0,
        shard_count: int = 1,
    ) -> int:
        """Zero-copy bounded-RAM whole-hand scan (`hand` + all seated `players` + `events`).

        Ideal for multi-player researches (e.g., Hero cluster vs Opponent cluster, board textures,
        3-bet pots) without ever leaking RAM on 10M–500M+ hand databases.
        - `player_id`: `0` = all hands, non-zero = CSR fast-path touching ONLY segments & blocks for that player.
        - `game_type`: `-1` = all, `0` = NLH, `1` = PLO4, `2` = PLO5, `3` = PLO6, `4` = ShortDeck.
        - `min_players`: `0` = all hands, `3` = strictly 3-max+ (excludes HU).
        - `shard_index`, `shard_count`: optional parallel worker sharding (`0 <= shard_index < shard_count`, `shard_count >= 1`).
          N workers running `shard_index=0..N-1` visit every matching hand once across segments.
        - `on_batch(items_ptr, count)` receives `PdHandBatchItemV2[count]` (or `PdHandBatchItem[count]` on legacy DLL).
          Return truthy to stop early.
        """
        s_cnt = _validate_uint("shard_count", shard_count, 0xFFFF_FFFF)
        if s_cnt < 1:
            raise ValueError(f"shard_count must be in 1..4294967295, got {shard_count!r}")
        s_idx = _validate_uint("shard_index", shard_index, 0xFFFF_FFFF)
        if s_idx >= s_cnt:
            raise ValueError(
                f"shard_index ({s_idx}) must satisfy 0 <= shard_index < shard_count ({s_cnt})"
            )
        if isinstance(game_type, bool) or not isinstance(game_type, int) or game_type < -1 or game_type > 255:
            raise ValueError(f"game_type must be an integer in -1..255, got {game_type!r}")
        min_p = _validate_uint("min_players", min_players, 255)
        bs = _validate_uint("batch_size", batch_size, 0xFFFF_FFFF)
        pid = _validate_uint("player_id", player_id, 0xFFFF_FFFF_FFFF_FFFF)

        self._require_open()
        use_v2 = hasattr(self._lib, "pd_iter_hands_filtered")
        if s_cnt > 1 and not hasattr(self._lib, "pd_iter_hands_sharded"):
            raise PokerDeskError(
                "Loaded pokerdesk.dll does not export pd_iter_hands_sharded for sharded scans (rebuild pd-ffi)"
            )
        if pid != 0 and not use_v2:
            raise PokerDeskError(
                "Loaded pokerdesk.dll does not export pd_iter_hands_filtered for player_id filtering (rebuild pd-ffi)"
            )
        if not use_v2 and not hasattr(self._lib, "pd_iter_hands"):
            raise PokerDeskError("Loaded pokerdesk.dll does not export pd_iter_hands (rebuild pd-ffi)")
        exc_box: List[BaseException] = []

        cb_factory = HAND_BATCH_V2_CB_TYPE if use_v2 else HAND_BATCH_CB_TYPE

        @cb_factory
        def _trampoline(items_ptr: Any, count: int, _ud: Any) -> int:
            try:
                stop = on_batch(items_ptr, count)
                return 1 if stop else 0
            except BaseException as exc:  # pragma: no cover
                exc_box.append(exc)
                return 1

        with self._handle_cond:
            if self._closing or not self._handle:
                raise PokerDeskError("PokerDesk database handle is closed")
            h = self._handle
            self._active_scans += 1
            self._active_ops += 1
        try:
            if s_cnt > 1:
                visited = int(
                    self._lib.pd_iter_hands_sharded(
                        h,
                        pid,
                        int(game_type),
                        min_p,
                        bs,
                        s_idx,
                        s_cnt,
                        _trampoline,
                        None,
                    )
                )
            elif use_v2:
                visited = int(
                    self._lib.pd_iter_hands_filtered(
                        h,
                        pid,
                        int(game_type),
                        min_p,
                        bs,
                        _trampoline,
                        None,
                    )
                )
            else:
                visited = int(
                    self._lib.pd_iter_hands(
                        h,
                        int(game_type),
                        min_p,
                        bs,
                        _trampoline,
                        None,
                    )
                )
        finally:
            with self._handle_cond:
                self._active_scans -= 1
                self._active_ops -= 1
                self._handle_cond.notify_all()
        if exc_box:
            raise exc_box[0]
        if visited < 0:
            err = self._lib.pd_last_error()
            raise PokerDeskError(err.decode("utf-8", errors="replace") if err else "pd_iter_hands failed")
        return visited

    def iter_player_hands(
        self,
        player_id: int = 0,
        *,
        batch_size: int = 1024,
    ) -> Iterator[Tuple[HandRec, PlayerHandRec, List[EventV2Rec]]]:
        """Streaming Python generator yielding `(HandRec, PlayerHandRec, [EventV2Rec])` tuples.

        For maximum throughput over millions of hands, prefer [`scan_player_hands_raw`].
        """
        pid = _validate_uint("player_id", player_id, 0xFFFF_FFFF_FFFF_FFFF)
        bs = _validate_uint("batch_size", batch_size, 0xFFFF_FFFF)
        self._require_open()

        def _gen() -> Iterator[Tuple[HandRec, PlayerHandRec, List[EventV2Rec]]]:
            q: queue.Queue[Any] = queue.Queue(maxsize=4)
            stop_ev = _AtomicFlag()
            aborted_by_close_ev = _AtomicFlag()
            worker_err: List[BaseException] = []

            def _on_batch(items_ptr: Any, count: int) -> bool:
                if stop_ev.is_set():
                    return True
                batch: List[Tuple[HandRec, PlayerHandRec, List[EventV2Rec]]] = []
                for i in range(count):
                    it = items_ptr[i]
                    hand_copy = HandRec.from_buffer_copy(it.hand.contents)
                    player_copy = PlayerHandRec.from_buffer_copy(it.player)
                    ev_n = int(it.event_count)
                    evs = [EventV2Rec.from_buffer_copy(it.events[j]) for j in range(ev_n)]
                    batch.append((hand_copy, player_copy, evs))
                while not stop_ev.is_set():
                    try:
                        q.put(batch, timeout=0.05)
                        return False
                    except queue.Full:
                        continue
                return True

            def _worker() -> None:
                try:
                    self.scan_player_hands_raw(player_id, _on_batch, batch_size=batch_size)
                except BaseException as exc:  # pragma: no cover
                    worker_err.append(exc)
                finally:
                    while True:
                        try:
                            q.put(_ITER_SENTINEL, timeout=0.05)
                            break
                        except queue.Full:
                            if stop_ev.is_set():
                                try:
                                    q.get_nowait()
                                except queue.Empty:
                                    pass

            t = threading.Thread(target=_worker, daemon=True)
            entry = (stop_ev, aborted_by_close_ev, q, t)
            with self._handle_cond:
                if self._closing or not self._handle:
                    raise PokerDeskError("PokerDesk database handle is closed")
                self._active_iters.add(entry)
            try:
                t.start()
            except BaseException:
                with self._handle_cond:
                    self._active_iters.discard(entry)
                    self._handle_cond.notify_all()
                raise

            try:
                while True:
                    if aborted_by_close_ev.is_set():
                        raise PokerDeskError(
                            "PokerDesk database handle was closed during iter_player_hands()"
                        )
                    try:
                        item = q.get(timeout=0.1)
                    except queue.Empty:
                        continue
                    if item is _ITER_SENTINEL:
                        break
                    for row in item:
                        if aborted_by_close_ev.is_set():
                            raise PokerDeskError(
                                "PokerDesk database handle was closed during iter_player_hands()"
                            )
                        yield row
                if aborted_by_close_ev.is_set():
                    raise PokerDeskError(
                        "PokerDesk database handle was closed during iter_player_hands()"
                    )
                if worker_err:
                    raise worker_err[0]
            finally:
                stop_ev.set()
                while t.is_alive() and t is not threading.current_thread():
                    while True:
                        try:
                            q.get_nowait()
                        except queue.Empty:
                            break
                    t.join(timeout=0.05)
                while True:
                    try:
                        q.get_nowait()
                    except queue.Empty:
                        break
                with self._handle_cond:
                    self._active_iters.discard(entry)
                    self._handle_cond.notify_all()

        return _gen()

    def eval_stats(
        self,
        stat_ids: Optional[Sequence[str]] = None,
        *,
        player_id: Optional[int] = None,
        player_name: Optional[str] = None,
        room: Optional[str] = None,
        alias_name: Optional[str] = None,
        alias_id: Optional[int] = None,
        cohort_name: Optional[str] = None,
        pack: Optional[str] = None,
        query: Optional[Dict[str, Any]] = None,
        config_path: Optional[str | Path] = None,
        popup_id: Optional[int] = None,
        popup_name: Optional[str] = None,
    ) -> Dict[str, Dict[str, Any]]:
        req: Dict[str, Any] = {}
        self._fill_subject_and_context(
            req,
            player_id=player_id,
            player_name=player_name,
            room=room,
            alias_name=alias_name,
            alias_id=alias_id,
            cohort_name=cohort_name,
            query=query,
            config_path=config_path,
            popup_id=popup_id,
            popup_name=popup_name,
        )
        if stat_ids is not None:
            req["stat_ids"] = list(stat_ids)
        if pack is not None:
            req["pack"] = pack
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_eval_stats_json(h, _c_utf8(json.dumps(req), "req")),
            )
            return dict(res["stats"])

    def inspect_cell(
        self,
        stat_id: str,
        *,
        player_id: Optional[int] = None,
        player_name: Optional[str] = None,
        room: Optional[str] = None,
        alias_name: Optional[str] = None,
        alias_id: Optional[int] = None,
        cohort_name: Optional[str] = None,
        query: Optional[Dict[str, Any]] = None,
        include_hands: bool = False,
        hand_set: str = "Action",
        minus_stat_id: Optional[str] = None,
        limit: int = 50,
        offset: int = 0,
        config_path: Optional[str | Path] = None,
        popup_id: Optional[int] = None,
        popup_name: Optional[str] = None,
    ) -> Dict[str, Any]:
        lim = _validate_uint("limit", limit, 0xFFFF_FFFF)
        off = _validate_uint("offset", offset, 0xFFFF_FFFF)
        req: Dict[str, Any] = {
            "stat_id": stat_id,
            "include_hands": include_hands,
            "hand_set": hand_set,
            "limit": lim,
            "offset": off,
        }
        self._fill_subject_and_context(
            req,
            player_id=player_id,
            player_name=player_name,
            room=room,
            alias_name=alias_name,
            alias_id=alias_id,
            cohort_name=cohort_name,
            query=query,
            config_path=config_path,
            popup_id=popup_id,
            popup_name=popup_name,
        )
        if minus_stat_id is not None:
            req["minus_stat_id"] = minus_stat_id
        with self._use_handle() as h:
            return _consume_json(
                self._lib,
                self._lib.pd_inspect_cell_json(h, _c_utf8(json.dumps(req), "req")),
            )

    def preview_stat(
        self,
        *,
        mode: str = "plain",
        kind: Optional[str] = None,
        plain: Optional[Dict[str, Any]] = None,
        expression: Optional[Dict[str, Any]] = None,
        player_id: Optional[int] = None,
        player_name: Optional[str] = None,
        room: Optional[str] = None,
        alias_name: Optional[str] = None,
        alias_id: Optional[int] = None,
        cohort_name: Optional[str] = None,
        query: Optional[Dict[str, Any]] = None,
        sample_limit: int = 10,
        config_path: Optional[str | Path] = None,
        popup_id: Optional[int] = None,
        popup_name: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Compile and evaluate a draft Plain or Expression stat directly against `.pddb`."""
        s_lim = _validate_uint("sample_limit", sample_limit, 0xFFFF_FFFF)
        if not hasattr(self._lib, "pd_preview_stat_json"):
            raise PokerDeskError("Loaded pokerdesk library does not export pd_preview_stat_json")
        req: Dict[str, Any] = {
            "mode": kind or mode,
            "sample_limit": s_lim,
        }
        if plain is not None:
            req["plain"] = plain
        if expression is not None:
            req["expression"] = expression
        self._fill_subject_and_context(
            req,
            player_id=player_id,
            player_name=player_name,
            room=room,
            alias_name=alias_name,
            alias_id=alias_id,
            cohort_name=cohort_name,
            query=query,
            config_path=config_path,
            popup_id=popup_id,
            popup_name=popup_name,
        )
        with self._use_handle() as h:
            return _consume_json(
                self._lib,
                self._lib.pd_preview_stat_json(
                    h, _c_utf8(json.dumps(req, ensure_ascii=False), "req")
                ),
            )

    def stats_catalog(
        self,
        *,
        config_path: Optional[str | Path] = None,
        popup_id: Optional[int] = None,
        popup_name: Optional[str] = None,
    ) -> Dict[str, Any]:
        return _stats_catalog_impl(
            self._lib,
            config_path=self._effective_config_path(config_path),
            popup_id=popup_id,
            popup_name=popup_name,
        )

    def list_custom_stats(
        self,
        *,
        category: Optional[str] = None,
        group: Optional[str] = None,
        config_path: Optional[str | Path] = None,
    ) -> List[Dict[str, Any]]:
        return _list_custom_stats_impl(
            self._lib,
            category=category,
            group=group,
            config_path=self._effective_config_path(config_path),
        )

    def save_custom_stat(
        self,
        stat_id: str,
        *,
        name: Optional[str] = None,
        kind: str = "plain",
        group: str = "Custom",
        plain: Optional[Dict[str, Any]] = None,
        expression: Optional[Dict[str, Any]] = None,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        return _save_custom_stat_impl(
            self._lib,
            stat_id,
            name=name,
            kind=kind,
            group=group,
            plain=plain,
            expression=expression,
            config_path=self._effective_config_path(config_path),
        )

    def delete_custom_stat(
        self,
        stat_id: str,
        *,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        return _delete_custom_stat_impl(
            self._lib,
            stat_id,
            config_path=self._effective_config_path(config_path),
        )

    def list_popups(
        self,
        *,
        config_path: Optional[str | Path] = None,
    ) -> List[Dict[str, Any]]:
        return _list_popups_impl(
            self._lib,
            config_path=self._effective_config_path(config_path),
        )

    def list_aliases(
        self,
        *,
        config_path: Optional[str | Path] = None,
    ) -> List[Dict[str, Any]]:
        """List global aliases stored in `config.sqlite`."""
        return _list_aliases_impl(
            self._lib,
            config_path=self._effective_config_path(config_path),
        )

    def resolve_alias(
        self,
        alias_name: Optional[str] = None,
        *,
        alias_id: Optional[int] = None,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        """Resolve a global (or DB-local legacy) alias into concrete `player_ids` in this `.pddb`."""
        if not hasattr(self._lib, "pd_resolve_alias_json"):
            raise PokerDeskError("Loaded pokerdesk library does not export pd_resolve_alias_json")
        req: Dict[str, Any] = {}
        if alias_name is not None:
            req["alias_name"] = alias_name
        if alias_id is not None:
            req["alias_id"] = _validate_uint("alias_id", alias_id, 0x7FFF_FFFF_FFFF_FFFF)
        eff_cfg = self._effective_config_path(config_path)
        _with_config_path(req, eff_cfg)
        with self._use_handle() as h:
            return _consume_json(
                self._lib,
                self._lib.pd_resolve_alias_json(
                    h, _c_utf8(json.dumps(req, ensure_ascii=False), "req")
                ),
            )

    def get_popup(
        self,
        popup_id: Optional[int] = None,
        *,
        name: Optional[str] = None,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        return _get_popup_impl(
            self._lib,
            popup_id=popup_id,
            name=name,
            config_path=self._effective_config_path(config_path),
        )

    def save_popup(
        self,
        popup: Dict[str, Any],
        *,
        popup_id: Optional[int] = None,
        name: Optional[str] = None,
        source: Optional[str] = None,
        theme: Optional[Dict[str, Any]] = None,
        overwrite: bool = False,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        return _save_popup_impl(
            self._lib,
            popup,
            popup_id=popup_id,
            name=name,
            source=source,
            theme=theme,
            overwrite=overwrite,
            config_path=self._effective_config_path(config_path),
        )

    def add_stat_to_popup(
        self,
        stat_id: str,
        *,
        popup_id: Optional[int] = None,
        new_popup_name: Optional[str] = None,
        page_id: Optional[str] = None,
        new_page_title: Optional[str] = None,
        label: Optional[str] = None,
        metric: Optional[str] = None,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        return _add_stat_to_popup_impl(
            self._lib,
            stat_id,
            popup_id=popup_id,
            new_popup_name=new_popup_name,
            page_id=page_id,
            new_page_title=new_page_title,
            label=label,
            metric=metric,
            config_path=self._effective_config_path(config_path),
        )

    def delete_popup(
        self,
        popup_id: Optional[int] = None,
        *,
        name: Optional[str] = None,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        return _delete_popup_impl(
            self._lib,
            popup_id=popup_id,
            name=name,
            config_path=self._effective_config_path(config_path),
        )

    def get_hand(self, hand_uid: int) -> Dict[str, Any]:
        uid = _validate_uint("hand_uid", hand_uid, 0xFFFF_FFFF_FFFF_FFFF)
        with self._use_handle() as h:
            res = _consume_json(self._lib, self._lib.pd_get_hand_json(h, uid))
            return dict(res["hand"])

    def save_research_run(
        self,
        title: str,
        kind: str,
        payload: Dict[str, Any],
        *,
        params: Optional[Dict[str, Any]] = None,
        script_path: Optional[str | Path] = None,
        folder: str = "",
    ) -> Dict[str, Any]:
        """Persist a custom research run directly into `meta.sqlite::research_runs`.

        Saved runs appear immediately in the PokerDesk UI Research & Scripts Hub with
        clickable `hand_uids` into the Hand Viewer and Replayer.
        """
        sp, sh = _file_sha256_short(script_path)
        params_dict = dict(params or {})
        open_uuid = getattr(self, "_open_db_uuid", "")
        open_sig = getattr(self, "_open_db_snapshot_sig", "")
        if open_uuid and not str(params_dict.get("db_uuid") or "").strip():
            params_dict["db_uuid"] = open_uuid
        if open_sig and not str(params_dict.get("db_snapshot_sig") or "").strip():
            params_dict["db_snapshot_sig"] = open_sig
        with self._use_handle() as h:
            stage_dir_raw = os.environ.get("POKERDESK_RUN_OUTPUT_DIR", "").strip()
            execution_id = os.environ.get("POKERDESK_EXECUTION_ID", "").strip()
            if stage_dir_raw and execution_id:
                stage_dir = Path(stage_dir_raw)
                stage_dir.mkdir(parents=True, exist_ok=True)
                staged_record = {
                    "execution_id": execution_id,
                    "title": title,
                    "kind": kind,
                    "script_path": sp,
                    "script_hash": sh,
                    "folder": folder,
                    "params": params_dict,
                    "payload": payload,
                }
                fd, tmp_name = tempfile.mkstemp(
                    prefix=".stage_", suffix=".json.tmp", dir=str(stage_dir)
                )
                try:
                    with os.fdopen(fd, "w", encoding="utf-8") as fh:
                        json.dump(staged_record, fh, ensure_ascii=False)
                    target_name = f"run_{uuid.uuid4().hex}.json"
                    os.replace(tmp_name, stage_dir / target_name)
                except BaseException:
                    try:
                        os.unlink(tmp_name)
                    except OSError:
                        pass
                    raise
                return {
                    "id": 0,
                    "staged": True,
                    "execution_id": execution_id,
                    "title": title,
                    "kind": kind,
                    "script_path": sp,
                    "script_hash": sh,
                    "folder": folder,
                    "params": params_dict,
                    "payload": payload,
                }
            params_str = json.dumps(params_dict, ensure_ascii=False)
            payload_str = json.dumps(payload, ensure_ascii=False)
            title_b = _c_utf8(title, "title")
            kind_b = _c_utf8(kind, "kind")
            sp_b = _c_utf8(sp, "script_path")
            sh_b = _c_utf8(sh, "script_hash")
            params_b = _c_utf8(params_str, "params")
            payload_b = _c_utf8(payload_str, "payload")
            folder_b = _c_utf8(folder, "folder")
            if hasattr(self._lib, "pd_save_research_run_in_folder_json"):
                res = _consume_json(
                    self._lib,
                    self._lib.pd_save_research_run_in_folder_json(
                        h,
                        title_b,
                        kind_b,
                        sp_b,
                        sh_b,
                        params_b,
                        payload_b,
                        folder_b,
                    ),
                )
            else:
                res = _consume_json(
                    self._lib,
                    self._lib.pd_save_research_run_json(
                        h,
                        title_b,
                        kind_b,
                        sp_b,
                        sh_b,
                        params_b,
                        payload_b,
                    ),
                )
            return dict(res["run"])

    def list_research_runs(
        self,
        *,
        kind: Optional[str] = None,
        limit: int = 50,
        offset: int = 0,
    ) -> List[Dict[str, Any]]:
        lim = _validate_uint("limit", limit, 0xFFFF_FFFF)
        off = _validate_uint("offset", offset, 0xFFFF_FFFF)
        k_bytes = _c_utf8(kind, "kind") if kind else None
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_list_research_runs_json(h, k_bytes, lim, off),
            )
            return list(res.get("runs", []))

    @classmethod
    def scan_h2n_config(
        cls,
        config_dir: str | Path,
        *,
        dll_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        lib = load_library(dll_path)
        return _consume_json(
            lib, lib.pd_scan_h2n_config_json(_c_utf8(str(config_dir), "config_dir"))
        )

    def import_h2n_popup(
        self,
        config_dir: str | Path,
        popup_name_or_all: str,
        *,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        eff_cfg = self._effective_config_path(config_path)
        with self._use_handle() as h:
            if hasattr(self._lib, "pd_import_h2n_popup_with_config_json"):
                cfg_bytes = _c_utf8(str(eff_cfg), "config_path") if eff_cfg is not None else None
                return _consume_json(
                    self._lib,
                    self._lib.pd_import_h2n_popup_with_config_json(
                        h,
                        _c_utf8(str(config_dir), "config_dir"),
                        _c_utf8(popup_name_or_all, "popup_name_or_all"),
                        cfg_bytes,
                    ),
                )
            if eff_cfg is not None:
                raise PokerDeskError(
                    "Loaded pokerdesk library does not export pd_import_h2n_popup_with_config_json for isolated config_path (rebuild pd-ffi)"
                )
            return _consume_json(
                self._lib,
                self._lib.pd_import_h2n_popup_json(
                    h,
                    _c_utf8(str(config_dir), "config_dir"),
                    _c_utf8(popup_name_or_all, "popup_name_or_all"),
                ),
            )

    def run_antifraud(
        self,
        profile: str = "wpn-mtt-v4",
        *,
        min_hands: Optional[int] = None,
        options: Optional[Dict[str, Any]] = None,
    ) -> Dict[str, Any]:
        opts = dict(options or {})
        if min_hands is not None:
            opts["min_hands"] = _validate_uint("min_hands", min_hands, 0xFFFF_FFFF_FFFF_FFFF)
        req = {"profile": profile, "options": opts}
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_run_antifraud_json(h, _c_utf8(json.dumps(req), "req")),
            )
            return dict(res["report"])

    def player_portrait(
        self,
        player_id: int,
        *,
        query: Optional[Dict[str, Any]] = None,
    ) -> Dict[str, Any]:
        pid = _validate_uint("player_id", player_id, 0xFFFF_FFFF_FFFF_FFFF)
        q_bytes = _c_utf8(json.dumps(query), "query") if query else None
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_player_portrait_json(h, pid, q_bytes),
            )
            return dict(res["portrait"])

    def compare_players(
        self,
        player_a_id: int,
        player_b_id: int,
        *,
        config: Optional[Dict[str, Any]] = None,
        preset: Optional[str] = None,
    ) -> Dict[str, Any]:
        pid_a = _validate_uint("player_a_id", player_a_id, 0xFFFF_FFFF_FFFF_FFFF)
        pid_b = _validate_uint("player_b_id", player_b_id, 0xFFFF_FFFF_FFFF_FFFF)
        eff_cfg: Optional[Dict[str, Any]] = dict(config) if config is not None else None
        if preset is not None:
            if eff_cfg is None:
                eff_cfg = {}
            eff_cfg["preset"] = str(preset)
        c_bytes = _c_utf8(json.dumps(eff_cfg), "config") if eff_cfg is not None else None
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_compare_players_json(h, pid_a, pid_b, c_bytes),
            )
            return dict(res["similarity"])

    def spin_blast_report(
        self,
        player_id: int,
        *,
        config: Optional[Dict[str, Any]] = None,
    ) -> Dict[str, Any]:
        pid = _validate_uint("player_id", player_id, 0xFFFF_FFFF_FFFF_FFFF)
        if not hasattr(self._lib, "pd_spin_blast_report_json"):
            raise PokerDeskError(
                "Loaded pokerdesk.dll does not export pd_spin_blast_report_json (rebuild pd-ffi)"
            )
        c_bytes = _c_utf8(json.dumps(config), "config") if config is not None else None
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_spin_blast_report_json(h, pid, c_bytes),
            )
            return dict(res["report"])

    def eval_dynamic_cohort(
        self,
        name: str,
        *,
        rule_expr: Optional[str] = None,
        rule: Optional[Dict[str, Any]] = None,
        save: bool = False,
        query: Optional[Dict[str, Any]] = None,
        config_path: Optional[str | Path] = None,
    ) -> Dict[str, Any]:
        req: Dict[str, Any] = {"name": name, "save": bool(save)}
        if rule_expr is not None:
            req["rule_expr"] = rule_expr
        if rule is not None:
            req["rule"] = rule
        if query is not None:
            req["query"] = query
        eff_cfg = self._effective_config_path(config_path)
        if eff_cfg is not None:
            req["config_path"] = str(eff_cfg)
        with self._use_handle() as h:
            if save:
                self._require_no_active_iterators("eval_dynamic_cohort(save=True)")
            res = _consume_json(
                self._lib,
                self._lib.pd_eval_dynamic_cohort_json(h, _c_utf8(json.dumps(req), "req")),
            )
            return dict(res["cohort"])

    def detect_behavioral(
        self,
        detector: str,
        *,
        config: Optional[Dict[str, Any]] = None,
        target_player_id: Optional[int] = None,
    ) -> Dict[str, Any]:
        eff_cfg: Optional[Dict[str, Any]] = dict(config) if config is not None else None
        if target_player_id is not None:
            if eff_cfg is None:
                eff_cfg = {}
            eff_cfg["target_player_id"] = _validate_uint(
                "target_player_id", target_player_id, 0xFFFF_FFFF_FFFF_FFFF
            )
        c_bytes = _c_utf8(json.dumps(eff_cfg), "config") if eff_cfg is not None else None
        with self._use_handle() as h:
            res = _consume_json(
                self._lib,
                self._lib.pd_detect_behavioral_json(h, _c_utf8(detector, "detector"), c_bytes),
            )
            return dict(res["report"])


def _call_config_json(lib: ctypes.CDLL, fn_name: str, req: Dict[str, Any]) -> Dict[str, Any]:
    if not hasattr(lib, fn_name):
        raise PokerDeskError(f"Loaded pokerdesk library does not export {fn_name}")
    payload = _c_utf8(json.dumps(req, ensure_ascii=False), "req")
    return _consume_json(lib, getattr(lib, fn_name)(payload))


def _with_config_path(req: Dict[str, Any], config_path: Optional[str | Path]) -> Dict[str, Any]:
    if config_path is not None:
        req["config_path"] = str(config_path)
    return req


def _stats_catalog_impl(
    lib: ctypes.CDLL,
    *,
    config_path: Optional[str | Path] = None,
    popup_id: Optional[int] = None,
    popup_name: Optional[str] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {}
    if popup_id is not None:
        req["popup_id"] = _validate_uint("popup_id", popup_id, 0x7FFF_FFFF_FFFF_FFFF)
    if popup_name is not None:
        req["popup_name"] = popup_name
    res = _call_config_json(lib, "pd_stats_catalog_json", _with_config_path(req, config_path))
    return {
        "stats": list(res.get("stats", [])),
        "numeric_fields": list(res.get("numeric_fields", [])),
    }


def _list_custom_stats_impl(
    lib: ctypes.CDLL,
    *,
    category: Optional[str] = None,
    group: Optional[str] = None,
    config_path: Optional[str | Path] = None,
) -> List[Dict[str, Any]]:
    req: Dict[str, Any] = {}
    cat = category if category is not None else group
    if cat is not None:
        req["category"] = cat
    res = _call_config_json(lib, "pd_list_custom_stats_json", _with_config_path(req, config_path))
    return list(res.get("stats", []))


def _save_custom_stat_impl(
    lib: ctypes.CDLL,
    stat_id: str,
    *,
    name: Optional[str] = None,
    kind: str = "plain",
    group: str = "Custom",
    plain: Optional[Dict[str, Any]] = None,
    expression: Optional[Dict[str, Any]] = None,
    config_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {
        "stat_id": stat_id,
        "kind": kind,
        "group": group,
    }
    if name is not None:
        req["name"] = name
    if plain is not None:
        req["plain"] = plain
    if expression is not None:
        req["expression"] = expression
    res = _call_config_json(lib, "pd_save_custom_stat_json", _with_config_path(req, config_path))
    return dict(res["stat"])


def _delete_custom_stat_impl(
    lib: ctypes.CDLL,
    stat_id: str,
    *,
    config_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {"stat_id": stat_id}
    return _call_config_json(lib, "pd_delete_custom_stat_json", _with_config_path(req, config_path))


def _list_popups_impl(
    lib: ctypes.CDLL,
    *,
    config_path: Optional[str | Path] = None,
) -> List[Dict[str, Any]]:
    res = _call_config_json(lib, "pd_list_popups_json", _with_config_path({}, config_path))
    return list(res.get("popups", []))


def _list_aliases_impl(
    lib: ctypes.CDLL,
    *,
    config_path: Optional[str | Path] = None,
) -> List[Dict[str, Any]]:
    if not hasattr(lib, "pd_list_aliases_json"):
        raise PokerDeskError("Loaded pokerdesk library does not export pd_list_aliases_json")
    res = _call_config_json(lib, "pd_list_aliases_json", _with_config_path({}, config_path))
    return list(res.get("aliases", []))


def _get_popup_impl(
    lib: ctypes.CDLL,
    *,
    popup_id: Optional[int] = None,
    name: Optional[str] = None,
    config_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {}
    if popup_id is not None:
        req["popup_id"] = _validate_uint("popup_id", popup_id, 0x7FFF_FFFF_FFFF_FFFF)
    if name is not None:
        req["name"] = name
    res = _call_config_json(lib, "pd_get_popup_json", _with_config_path(req, config_path))
    return dict(res["popup"])


def _save_popup_impl(
    lib: ctypes.CDLL,
    popup: Dict[str, Any],
    *,
    popup_id: Optional[int] = None,
    name: Optional[str] = None,
    source: Optional[str] = None,
    theme: Optional[Dict[str, Any]] = None,
    overwrite: bool = False,
    config_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {
        "popup": popup,
        "overwrite": bool(overwrite),
    }
    if popup_id is not None:
        req["popup_id"] = _validate_uint("popup_id", popup_id, 0x7FFF_FFFF_FFFF_FFFF)
    if name is not None:
        req["name"] = name
    if source is not None:
        req["source"] = source
    if theme is not None:
        req["theme"] = theme
    return _call_config_json(lib, "pd_save_popup_json", _with_config_path(req, config_path))


def _add_stat_to_popup_impl(
    lib: ctypes.CDLL,
    stat_id: str,
    *,
    popup_id: Optional[int] = None,
    new_popup_name: Optional[str] = None,
    page_id: Optional[str] = None,
    new_page_title: Optional[str] = None,
    label: Optional[str] = None,
    metric: Optional[str] = None,
    config_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {"stat_id": stat_id}
    if popup_id is not None:
        req["popup_id"] = _validate_uint("popup_id", popup_id, 0x7FFF_FFFF_FFFF_FFFF)
    if new_popup_name is not None:
        req["new_popup_name"] = new_popup_name
    if page_id is not None:
        req["page_id"] = page_id
    if new_page_title is not None:
        req["new_page_title"] = new_page_title
    if label is not None:
        req["label"] = label
    if metric is not None:
        req["metric"] = metric
    return _call_config_json(lib, "pd_add_stat_to_popup_json", _with_config_path(req, config_path))


def _delete_popup_impl(
    lib: ctypes.CDLL,
    *,
    popup_id: Optional[int] = None,
    name: Optional[str] = None,
    config_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    req: Dict[str, Any] = {}
    if popup_id is not None:
        req["popup_id"] = _validate_uint("popup_id", popup_id, 0x7FFF_FFFF_FFFF_FFFF)
    if name is not None:
        req["name"] = name
    return _call_config_json(lib, "pd_delete_popup_json", _with_config_path(req, config_path))


def stats_catalog(
    *,
    config_path: Optional[str | Path] = None,
    popup_id: Optional[int] = None,
    popup_name: Optional[str] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Return built-in + custom stat definitions and numeric filter fields without an open `.pddb`."""
    return _stats_catalog_impl(
        load_library(dll_path),
        config_path=config_path,
        popup_id=popup_id,
        popup_name=popup_name,
    )


def list_custom_stats(
    *,
    category: Optional[str] = None,
    group: Optional[str] = None,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> List[Dict[str, Any]]:
    """List custom stats saved in `config.sqlite` without opening HTTP or a `.pddb`."""
    return _list_custom_stats_impl(
        load_library(dll_path),
        category=category,
        group=group,
        config_path=config_path,
    )


def save_custom_stat(
    stat_id: str,
    *,
    name: Optional[str] = None,
    kind: str = "plain",
    group: str = "Custom",
    plain: Optional[Dict[str, Any]] = None,
    expression: Optional[Dict[str, Any]] = None,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Validate and save a custom stat directly to `config.sqlite` (auto-reloaded by live UI)."""
    return _save_custom_stat_impl(
        load_library(dll_path),
        stat_id,
        name=name,
        kind=kind,
        group=group,
        plain=plain,
        expression=expression,
        config_path=config_path,
    )


def delete_custom_stat(
    stat_id: str,
    *,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Delete a custom stat from `config.sqlite`."""
    return _delete_custom_stat_impl(
        load_library(dll_path),
        stat_id,
        config_path=config_path,
    )


def list_popups(
    *,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> List[Dict[str, Any]]:
    """List all popups stored in `config.sqlite` without opening HTTP."""
    return _list_popups_impl(load_library(dll_path), config_path=config_path)


def list_aliases(
    *,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> List[Dict[str, Any]]:
    """List all global aliases stored in `config.sqlite` without opening HTTP."""
    return _list_aliases_impl(load_library(dll_path), config_path=config_path)


def get_popup(
    popup_id: Optional[int] = None,
    *,
    name: Optional[str] = None,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Load full layout & theme of a popup by ID or name directly from `config.sqlite`."""
    return _get_popup_impl(
        load_library(dll_path),
        popup_id=popup_id,
        name=name,
        config_path=config_path,
    )


def save_popup(
    popup: Dict[str, Any],
    *,
    popup_id: Optional[int] = None,
    name: Optional[str] = None,
    source: Optional[str] = None,
    theme: Optional[Dict[str, Any]] = None,
    overwrite: bool = False,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Validate and save (create or update) a custom/imported popup in `config.sqlite`."""
    return _save_popup_impl(
        load_library(dll_path),
        popup,
        popup_id=popup_id,
        name=name,
        source=source,
        theme=theme,
        overwrite=overwrite,
        config_path=config_path,
    )


def add_stat_to_popup(
    stat_id: str,
    *,
    popup_id: Optional[int] = None,
    new_popup_name: Optional[str] = None,
    page_id: Optional[str] = None,
    new_page_title: Optional[str] = None,
    label: Optional[str] = None,
    metric: Optional[str] = None,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Insert or update a stat cell on a popup page directly in `config.sqlite`."""
    return _add_stat_to_popup_impl(
        load_library(dll_path),
        stat_id,
        popup_id=popup_id,
        new_popup_name=new_popup_name,
        page_id=page_id,
        new_page_title=new_page_title,
        label=label,
        metric=metric,
        config_path=config_path,
    )


def canonical_position(
    raw_position: int,
    n_players: int,
    preflop_flags: int = 0,
    hand_flags: int = 0,
    *,
    dll_path: Optional[str | Path] = None,
) -> int:
    """Resolve canonical table position code (SB/BB/EP/EP1/EP2/MP/LJ/HJ/CO/BTN) via `pokerdesk.dll`."""
    global _DEFAULT_CANON_POS_FN
    raw_p = _validate_uint("raw_position", raw_position, 255)
    n_p = _validate_uint("n_players", n_players, 255)
    pf_f = _validate_uint("preflop_flags", preflop_flags, 0xFFFF_FFFF_FFFF_FFFF)
    h_f = _validate_uint("hand_flags", hand_flags, 0xFFFF_FFFF)
    fn = _DEFAULT_CANON_POS_FN if dll_path is None else None
    if fn is None:
        lib = load_library(dll_path)
        if not hasattr(lib, "pd_canonical_position"):
            raise PokerDeskError(
                "Loaded pokerdesk library does not export pd_canonical_position (rebuild pd-ffi)"
            )
        fn = lib.pd_canonical_position
        if dll_path is None:
            _DEFAULT_CANON_POS_FN = fn
    return int(fn(raw_p, n_p, pf_f, h_f))


def canonical_position_name(
    raw_position: int,
    n_players: int,
    preflop_flags: int = 0,
    hand_flags: int = 0,
    *,
    dll_path: Optional[str | Path] = None,
) -> str:
    """Resolve canonical table position label (`EP`, `EP1`, `EP2`, `MP`, `LJ`, `HJ`, `CO`, `BTN`, `SB`, `BB`)."""
    code = canonical_position(
        raw_position,
        n_players,
        preflop_flags,
        hand_flags,
        dll_path=dll_path,
    )
    return POSITION_NAMES.get(code, "UNK")


def delete_popup(
    popup_id: Optional[int] = None,
    *,
    name: Optional[str] = None,
    config_path: Optional[str | Path] = None,
    dll_path: Optional[str | Path] = None,
) -> Dict[str, Any]:
    """Delete a popup by ID or name from `config.sqlite`."""
    return _delete_popup_impl(
        load_library(dll_path),
        popup_id=popup_id,
        name=name,
        config_path=config_path,
    )


__all__ = [
    "ACTION_ALLIN",
    "ACTION_BET",
    "ACTION_CALL",
    "ACTION_CHECK",
    "ACTION_FOLD",
    "ACTION_RAISE",
    "CURRENCY_BRL",
    "CURRENCY_CAD",
    "CURRENCY_CHIPS",
    "CURRENCY_CNY",
    "CURRENCY_EUR",
    "CURRENCY_GBP",
    "CURRENCY_OTHER",
    "CURRENCY_USD",
    "CURRENCY_USDT",
    "EV_FLAG_ALLIN_ON_POST",
    "EV_FLAG_EFFECTIVE_ALLIN",
    "EV_FLAG_FACING_ALLIN",
    "EV_FLAG_H2N_ALLIN_15BB",
    "EV_FLAG_INCOMPLETE_ALLIN",
    "EV_FLAG_IS_AGGRESSIVE",
    "EV_FLAG_IS_FIRST_ACTOR_STREET",
    "EV_FLAG_IS_IP_ALL",
    "EV_FLAG_IS_LAST_AGGR_STREET",
    "EV_FLAG_IS_OOP_ALL",
    "EV_FLAG_IS_PFA",
    "EV_FLAG_IS_VOLUNTARY",
    "EV_FLAG_RAISE_AVAIL",
    "EV_FLAG_RAISE_NONALLIN_AVAIL",
    "EV_FLAG_REL_POS_FIRST",
    "EV_FLAG_REL_POS_LAST",
    "EV_FLAG_REL_POS_MIDDLE",
    "EV_FLAG_STRICT_ALLIN",
    "EV_FLAG_SYNTHESIZED_FOLD",
    "EventV2Rec",
    "FORMAT_ALL_IN_OR_FOLD",
    "FORMAT_BLAST_SPIN",
    "FORMAT_CASH",
    "FORMAT_MTT",
    "FORMAT_MYSTERY_BOUNTY",
    "FORMAT_PKO",
    "FORMAT_SNAP_ZOOM",
    "FORMAT_SNG",
    "GAME_NLH",
    "GAME_PLO4",
    "GAME_PLO5",
    "GAME_PLO6",
    "GAME_SHORT_DECK",
    "HAND_FLAG_FIXED_SHORT_BB",
    "HAND_FLAG_HAS_ALLIN_EQUITY",
    "HAND_FLAG_HAS_BOMB_POT",
    "HAND_FLAG_HAS_CASHOUT",
    "HAND_FLAG_HAS_DEAD_SB",
    "HAND_FLAG_HAS_EXPOSED_CARDS",
    "HAND_FLAG_HAS_PKO",
    "HAND_FLAG_HAS_RIT",
    "HAND_FLAG_HAS_SPLASH",
    "HAND_FLAG_HAS_STRADDLE",
    "HAND_FLAG_HAS_TIMINGS",
    "HAND_FLAG_HAS_TWO_BOARDS",
    "HAND_FLAG_IS_HU_TABLE",
    "PF_FLAG_BB_ON_BTN",
    "PF_FLAG_BB_WALK",
    "PF_FLAG_CALL_3BET",
    "PF_FLAG_CBET_FLOP",
    "PF_FLAG_CBET_FLOP_OPP",
    "PF_FLAG_COLD_CALL",
    "PF_FLAG_DEAD_SB_HAND",
    "PF_FLAG_FOLD_TO_3BET",
    "PF_FLAG_FOLD_TO_3BET_OPP",
    "PF_FLAG_FOLD_TO_CBET_FLOP",
    "PF_FLAG_FOLD_TO_CBET_FLOP_OPP",
    "PF_FLAG_FOUR_BET",
    "PF_FLAG_FOUR_BET_OPP",
    "PF_FLAG_HAD_ALLIN",
    "PF_FLAG_HAS_HOLE_CARDS",
    "PF_FLAG_HU_TABLE",
    "PF_FLAG_IS_HERO",
    "PF_FLAG_LIMP",
    "PF_FLAG_LIMP_OPP",
    "PF_FLAG_LOST_AT_SD",
    "PF_FLAG_PFR",
    "PF_FLAG_POSTED_STRADDLE",
    "PF_FLAG_RFI",
    "PF_FLAG_RFI_OPP",
    "PF_FLAG_SAW_FLOP",
    "PF_FLAG_SAW_RIVER",
    "PF_FLAG_SAW_TURN",
    "PF_FLAG_SB_ON_BTN",
    "PF_FLAG_SQUEEZE",
    "PF_FLAG_THREE_BET",
    "PF_FLAG_THREE_BET_OPP",
    "PF_FLAG_VPIP",
    "PF_FLAG_WENT_TO_SD",
    "PF_FLAG_WON_ANY_POT",
    "PF_FLAG_WON_AT_SD",
    "PF_FLAG_WWSF_WON",
    "POS_BB",
    "POS_BTN",
    "POS_CO",
    "POS_EP",
    "POS_HJ",
    "POS_LJ",
    "POS_SB",
    "POS_UNK",
    "POS_UTG",
    "POS_UTG1",
    "POS_UTG2",
    "POSITION_NAMES",
    "canonical_position",
    "canonical_position_name",
    "EV_NET_UNITS_PENDING",
    "PF_FLAG_EV_PENDING",
    "HandRec",
    "PdHandBatchItem",
    "PdHandBatchItemV2",
    "PdPlayerHandBatchItem",
    "PlayerHandRec",
    "PokerDesk",
    "PokerDeskError",
    "ROOM_CHICO",
    "ROOM_CLAWPOKER",
    "ROOM_CLUBGG",
    "ROOM_COINPOKER",
    "ROOM_GGPOKER",
    "ROOM_IPOKER",
    "ROOM_POKER888",
    "ROOM_POKERSTARS",
    "ROOM_SUPREMA",
    "ROOM_UNKNOWN",
    "ROOM_WINAMAX",
    "ROOM_WPN",
    "ROOM_WPT_GLOBAL",
    "STREET_FLOP",
    "STREET_PREFLOP",
    "STREET_RIVER",
    "STREET_TURN",
    "UNIT_SCALE",
    "add_stat_to_popup",
    "delete_custom_stat",
    "delete_popup",
    "find_pokerdesk_dll",
    "get_popup",
    "honest_summary",
    "list_aliases",
    "list_custom_stats",
    "list_popups",
    "save_custom_stat",
    "save_popup",
    "stats_catalog",
]
