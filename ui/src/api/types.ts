/* ============================================================================
 * PokerDesk API Contract Types (100% aligned with docs/API-CONTRACT.md)
 * ============================================================================ */

export type Room =
  | '888poker'
  | 'coinpoker'
  | 'pokerstars'
  | 'ggpoker'
  | 'wpn'
  | 'winamax'
  | 'ipoker'
  | 'wpt'
  | 'chico'
  | 'clubgg'
  | 'suprema'
  | 'clawpoker'
  | 'partypoker'
  | 'pppoker'
  | 'pokerdom'
  | 'xpoker'
  | 'vbet'
  | 'autopilotpoker'
  | 'unknown';

export type GameType = 'nlh' | 'plo4' | 'plo5' | 'plo6' | 'short_deck';

export type GameFormat =
  | 'cash'
  | 'cash_hu'
  | 'mtt'
  | 'pko'
  | 'mystery_bounty'
  | 'blast_spin'
  | 'sng'
  | 'snap_zoom'
  | 'allin_or_fold'
  | 'satellite'
  | 'flipout'
  | 'battle_royale'
  | 'rocket_dash';

export type BattleRoyaleStage = 'rush' | 'flipout' | 'mystery_ft';

export type MysteryBountyPhase = 'pre_bounty' | 'active';

export type Currency = 'chips' | 'usd' | 'eur' | 'gbp' | 'usdt' | 'cny' | 'cad' | 'brl' | 'rub' | 'other';

export type Position =
  | 'EP'
  | 'EP1'
  | 'EP2'
  | 'MP'
  | 'LJ'
  | 'HJ'
  | 'CO'
  | 'BTN'
  | 'SB'
  | 'BB'
  | 'UNK';

export type Street = 'preflop' | 'flop' | 'turn' | 'river' | 'showdown' | 'meta';

export type SizingBasis =
  | 'amount_to_pot'
  | 'amount_to_initial_pot'
  | 'amount_to_prev_action'
  | 'pl_pot_pct'
  | 'in_bb';

export type HandSet = 'action' | 'miss' | 'opportunity';

export type PostflopCategory = 'air' | 'draw' | 'weak' | 'medium' | 'strong' | 'monster';

export type AllInMode = 'strict' | 'h2n_15bb';

export type ActionColorKind = 'fold' | 'check' | 'call' | 'bet_raise' | 'allin' | 'neutral';

export type SubjectSpec =
  | { kind: 'all' }
  | { kind: 'player'; player_id: number }
  | { kind: 'alias'; alias_id: number }
  | { kind: 'cohort'; cohort_id: number }
  | { kind: 'room'; rooms: Room[] };

export interface StackFilterSpec {
  basis:
    | 'own_stack'
    | 'eff_stack_at_decision'
    | 'eff_stack_vpiped'
    | 'pairwise_postflop'
    | 'starting_own_stack'
    | 'starting_eff_stack';
  min_bb?: number | null;
  max_bb?: number | null;
  max_exclusive?: boolean;
}

export interface FilterSpec {
  rooms?: Room[];
  game_types?: GameType[];
  game_formats?: GameFormat[];
  battle_royale_stages?: BattleRoyaleStage[];
  min_stage_x?: number | null;
  max_stage_x?: number | null;
  mystery_bounty_phase?: MysteryBountyPhase | null;
  min_bb?: number | null;
  max_bb?: number | null;
  min_level?: number | null;
  max_level?: number | null;
  min_buyin_cents?: number | null;
  max_buyin_cents?: number | null;
  only_unknown_buyin?: boolean;
  min_timestamp_utc?: number | null;
  max_timestamp_utc?: number | null;
  min_table_max?: number | null;
  max_table_max?: number | null;
  min_players?: number | null;
  max_players?: number | null;
  positions?: Position[];
  stack_filters?: StackFilterSpec[];
  allin_mode?: AllInMode;
  exclude_walks?: boolean;
  only_with_hole_cards?: boolean;
}

/* 1. Health & Databases */
export interface HealthResponse {
  status: string;
  version: string;
  active_db_path: string | null;
  active_db_hands: number;
  active_db_uuid?: string | null;
  active_db_snapshot_sig?: string | null;
  uptime_secs: number;
  opening_db_path?: string | null;
  opening_segments_done?: number;
  opening_segments_total?: number;
  opening_db_error?: string | null;
  agent_guide_path?: string | null;
  python_sdk_dir?: string | null;
  dll_path?: string | null;
  offline_edition?: boolean;
}

export interface BackfillTournamentsResponse {
  ok: boolean;
  segments_scanned: number;
  segments_written: number;
  hands_tagged: number;
}

export interface BackfillFormatsBuyinsResponse {
  ok: boolean;
  segments_scanned: number;
  segments_written: number;
  hands_updated: number;
  tourney_segments_written: number;
  tourney_hands_tagged: number;
}

export interface GameTypeCountDto {
  game_type: GameType;
  count: number;
}

export interface GameFormatCountDto {
  game_format: string;
  count: number;
}

export interface DatabaseInfo {
  name: string;
  path: string;
  is_active: boolean;
  format_version: number;
  active_segments: number;
  total_hands: number;
  tombstoned_hands: number;
  total_events: number;
  total_player_hands: number;
  unique_players: number;
  uploads_count: number;
  tombstoned_uploads_count: number;
  quarantined_hands: number;
  card_overlays_live: number;
  min_timestamp_utc: number | null;
  max_timestamp_utc: number | null;
  disk_bytes: number;
  bytes_per_hand?: number | null;
  db_uuid?: string;
  db_snapshot_sig: string;
  game_types?: GameTypeCountDto[];
  game_formats?: GameFormatCountDto[];
  summary_dirty?: boolean;
  ev_overlay_backfill_pending?: boolean;
  needs_formats_backfill?: boolean;
  summary_loading?: boolean;
}

export interface SizingBucketsConfig {
  postflop_pot_edges: number[];
  preflop_bb_edges: number[];
}

export interface GlobalSettingsDto {
  h2n_config_dir: string | null;
  h2n_config_connected?: boolean;
  antifraud_profiles_dir: string | null;
  last_db_path: string | null;
  recent_dbs: string[];
  sizing_buckets?: SizingBucketsConfig;
  ui_language?: 'ru' | 'en';
  ui_theme?: 'dark' | 'light' | 'neon' | 'aqua';
  last_subject_by_db?: Record<string, unknown>;
  ui_prefs?: Record<string, unknown>;
  import_rename_hero_enabled?: boolean;
  import_rename_hero_nick?: string;
  hero_nick_presets?: string[];
}

export interface ExportConfigResponse {
  format: string;
  output_path: string | null;
  bytes_written: number;
  popups_count: number;
  custom_stats_count: number;
  research_presets_count: number;
  aliases_count?: number;
  has_sizing_buckets: boolean;
  pack?: Record<string, unknown>;
}

export type PopupConflictPolicy = 'overwrite' | 'rename' | 'skip';

export interface ImportConfigResponse {
  popups_imported: number;
  popups_updated?: number;
  popups_renamed?: number;
  popups_skipped?: number;
  custom_stats_imported: number;
  custom_stats_renamed?: number;
  custom_stats_skipped?: number;
  research_presets_imported: number;
  research_presets_renamed?: number;
  research_presets_skipped?: number;
  aliases_imported?: number;
  aliases_renamed?: number;
  aliases_skipped?: number;
  sizing_buckets_updated: boolean;
  popup_names: string[];
  conflicting_popup_names?: string[];
  conflicting_custom_stat_ids?: string[];
  conflicting_preset_names?: string[];
  conflicting_alias_names?: string[];
  sizing_buckets_conflict?: boolean;
  total_conflicts?: number;
  custom_stats_remapped?: Record<string, string>;
  first_popup_id: number | null;
}

export interface CustomStatDto {
  stat_id: string;
  name: string;
  kind: 'plain' | 'expression' | string;
  group: string;
  definition: Record<string, unknown>;
  created_at: number;
  updated_at: number;
}

export interface DatabasesResponse {
  active_path: string | null;
  databases: DatabaseInfo[];
  summaries_refreshing?: boolean;
}

/* 2. Import, Uploads, Rollback, Compaction & Quarantine */
export interface ImportJobStartResponse {
  job_id: string;
  status?: string;
  path?: string;
  store_raw_text?: boolean;
}

export interface ImportJobStatus {
  job_id: string;
  db_path?: string | null;
  status: 'running' | 'done' | 'cancelled' | 'error';
  phase?: 'scanning' | 'extracting' | 'importing' | 'finishing' | 'done' | 'cancelled' | 'error' | string;
  upload_id?: number | null;
  path?: string;
  store_raw_text?: boolean;
  files_done: number;
  files_total: number;
  current_file: string | null;
  bytes_read: number;
  bytes_total: number;
  hands_parsed: number;
  hands_inserted: number;
  hands_deduped: number;
  cards_merged: number;
  hands_quarantined: number;
  hands_per_sec: number;
  instant_hands_per_sec?: number;
  elapsed_sec: number;
  eta_sec: number | null;
  db_size_bytes: number;
  summaries_imported?: number;
  warnings?: string[];
  error: string | null;
}

export interface ImportReceipt {
  upload_id: number;
  segment_id: number;
  source_path: string;
  hands_parsed: number;
  hands_inserted: number;
  hands_deduped: number;
  cards_merged: number;
  hands_quarantined: number;
  summaries_imported?: number;
  first_hand_uid: number | null;
  last_hand_uid: number | null;
  rooms: string[];
  duration_ms: number;
  hands_per_sec: number;
  files_scanned?: number;
  warnings?: string[];
  no_hands_recognised?: string | null;
}

export interface UploadRecord {
  upload_id: number;
  created_at: number;
  source_path: string;
  rooms: string[];
  hands_parsed: number;
  hands_inserted: number;
  hands_deduped: number;
  cards_merged: number;
  hands_quarantined: number;
  tombstoned: boolean;
}

export interface CompactReport {
  segments_before: number;
  segments_after: number;
  hands_kept: number;
  hands_purged: number;
  overlays_kept: number;
  overlays_purged: number;
  duration_ms: number;
}

export interface CompactJobStartResponse {
  job_id: string;
  db_path: string;
}

export interface CompactJobStatus {
  job_id: string;
  db_path: string;
  db_name: string;
  status: 'running' | 'done' | 'cancelled' | 'error';
  phase: 'repacking' | 'flushing' | 'indexing' | 'cleanup' | 'done' | 'cancelled' | 'error' | string;
  segments_done: number;
  segments_total: number;
  segments_after: number;
  hands_done: number;
  hands_total: number;
  hands_kept: number;
  hands_purged: number;
  overlays_kept: number;
  overlays_purged: number;
  cleanup_done: number;
  cleanup_total: number;
  disk_bytes_before: number;
  disk_bytes_after: number;
  elapsed_sec: number;
  hands_per_sec: number;
  eta_sec: number | null;
  error: string | null;
}

export interface QuarantineItem {
  id: number;
  upload_id: number;
  source_path: string;
  room_hint: string;
  reason: string;
  raw_snippet: string;
  created_at: number;
}

export interface QuarantineResponse {
  total_live_quarantined: number;
  items: QuarantineItem[];
}

/* 3. Players, Aliases & Cohorts */
export type PlayerMarkKind = 'review' | 'false' | 'flagged' | 'clear';

export interface PlayerDto {
  player_id: number;
  room: Room;
  room_id: number;
  name: string;
  hands: number;
  vpip_pct: number | null;
  pfr_pct: number | null;
  net_bb: number | null;
  ev_bb: number | null;
  bb_per_100: number | null;
  ev_bb_per_100: number | null;
  mark: string | null;
  note: string | null;
  stats_unavailable?: boolean;
  stats_status?: string | null;
  ev_backfill_pending?: boolean;
}

export interface PlayersResponse {
  total: number;
  limit: number;
  offset: number;
  players: PlayerDto[];
}

export interface PlayerGraphPointDto {
  hand_index: number;
  timestamp_utc: number;
  net_bb: number;
  ev_bb: number | null;
  sd_bb: number;
  nsd_bb: number;
  net_cash: number;
  ev_cash: number | null;
  sd_cash: number;
  nsd_cash: number;
  net_chips?: number;
  ev_chips?: number | null;
  sd_chips?: number;
  nsd_chips?: number;
}

export interface PlayerGraphResponse {
  subject_label: string;
  subject_kind: string;
  total_hands: number;
  seat_hands?: number;
  tournaments_count?: number;
  currency_symbol: string;
  eval_ms: number;
  net_bb: number;
  ev_bb: number | null;
  sd_bb: number;
  nsd_bb: number;
  rake_bb: number;
  splash_bb?: number;
  fees_bb?: number;
  net_cash: number;
  ev_cash: number | null;
  sd_cash: number;
  nsd_cash: number;
  rake_cash: number;
  splash_cash?: number;
  fees_cash?: number;
  net_chips?: number;
  ev_chips?: number | null;
  sd_chips?: number;
  nsd_chips?: number;
  bb_per_100: number | null;
  ev_bb_per_100: number | null;
  sd_bb_per_100: number | null;
  nsd_bb_per_100: number | null;
  chips_per_100?: number | null;
  ev_chips_per_100?: number | null;
  sd_chips_per_100?: number | null;
  nsd_chips_per_100?: number | null;
  cev_per_game?: number | null;
  net_chips_per_game?: number | null;
  ev_backfill_pending?: boolean;
  points: PlayerGraphPointDto[];
}

export interface AliasMemberDto {
  player_id?: number | null;
  room: string;
  player_name: string;
  min_timestamp_utc?: number | null;
  max_timestamp_utc?: number | null;
  hands?: number | null;
}

export interface AliasDto {
  alias_id: number;
  name: string;
  folder?: string;
  members: AliasMemberDto[];
  matched_members?: number;
  total_hands?: number;
  created_at: number;
}

export interface AliasListResponse {
  aliases: AliasDto[];
  folders?: string[];
}

export interface AliasImportH2nResponse {
  imported: number;
  skipped: number;
  total_member_links: number;
  aliases: AliasDto[];
}

export interface ScanH2nAliasItemDto {
  id: number;
  name: string;
  player_count: number;
  matched_players: number;
  total_hands: number;
  already_imported: boolean;
  file_count: number;
  sample_players: string[];
}

export interface ScanH2nAliasesResponse {
  config_path: string;
  aliases_dir: string;
  scan_ms: number;
  alias_files: number;
  failures: number;
  db_loaded: boolean;
  aliases: ScanH2nAliasItemDto[];
}

export interface BatchDeleteAliasesResponse {
  deleted_count: number;
  requested_count: number;
}

export interface CohortCondition {
  stat_id: string;
  op: '>=' | '<=' | '>' | '<' | '==' | '!=';
  value: number;
}

export interface CohortRule {
  min_hands: number;
  conditions: CohortCondition[];
  filter?: FilterSpec | null;
}

export interface CohortDto {
  cohort_id: number;
  name: string;
  folder?: string;
  mode: 'explicit' | 'dynamic';
  rule?: CohortRule | null;
  membership_hash: string;
  member_count: number;
  player_ids?: number[];
  created_at: number;
}

export interface CohortListResponse {
  cohorts: CohortDto[];
  folders?: string[];
}

/* 4. H2N3 Config Scanner & Importer */
export interface H2nScanProfileSummary {
  id: number;
  name: string;
  is_hud: boolean;
  was_encrypted: boolean;
  page_count: number;
  pack_name: string | null;
}

export interface H2nScanAliasSummary {
  id: number;
  name: string;
  player_count: number;
}

export interface H2nSizingPreset {
  id_short: number;
  description: string;
  hand_stage: string;
  to_pot: boolean;
  in_bb: boolean;
  to_prev_action: boolean;
  min: number | null;
  max: number | null;
}

export interface H2nScanResponse {
  config_path: string;
  scan_ms: number;
  stats: {
    total_files_seen: number;
    popup_profiles: number;
    hud_profiles: number;
    filter_files: number;
    unique_filters: number;
    expression_files: number;
    unique_expressions: number;
    aliases: number;
    failures: number;
  };
  popups: H2nScanProfileSummary[];
  huds: H2nScanProfileSummary[];
  aliases: H2nScanAliasSummary[];
  sizing_presets: H2nSizingPreset[];
}

export interface H2nImportResultItem {
  popup_id: number;
  name: string;
  source: string;
  action?: 'created' | 'updated' | 'renamed' | string;
  page_count: number;
  cell_count: number;
  filters_resolved: number;
  expressions_resolved: number;
  missing_filters: number;
  was_encrypted: boolean;
}

export interface H2nImportResponse {
  imported: H2nImportResultItem[];
  skipped?: string[];
  errors: string[];
}

/* 5. Popups & Evaluation */
export interface PopupSummaryDto {
  popup_id: number;
  name: string;
  source: string;
  page_count: number;
  is_hud: boolean;
  was_encrypted: boolean;
  created_at: number;
  updated_at: number;
}

export interface PopupColorRange {
  from: number | null;
  to: number | null;
  fg?: string | null;
  bg?: string | null;
  color?: string | null;
}

export interface PopupCellStyle {
  bg?: string | null;
  fg?: string | null;
  font_size?: number | null;
  bold?: boolean;
  underline?: boolean;
  align?: 'left' | 'center' | 'right' | 'stretch';
  valign?: 'top' | 'center' | 'bottom' | 'stretch';
  border_color?: string | null;
  border_sides?: string | null;
  border_width?: number | null;
  padding?: [number, number, number, number] | null;
  color_ranges?: PopupColorRange[];
  decimals?: number | null;
  min_sample?: number | null;
}

export type PopupCellKind =
  | 'empty'
  | 'text'
  | 'stat'
  | 'derived'
  | 'badge'
  | 'diagram_preflop'
  | 'diagram_postflop'
  | 'hands_counter'
  | 'system'
  | 'notes';

export interface PopupPanelMeta {
  panel_idx: number;
  x: number;
  y: number;
  rows: number;
  cols: number;
}

export interface PopupCellLayout {
  cell_id: string;
  panel_idx?: number;
  row: number;
  col: number;
  row_span: number;
  col_span: number;
  kind: PopupCellKind;
  label?: string | null;
  text?: string | null;
  stat_id?: string | null;
  filter_id?: number | null;
  expression_id?: number | null;
  metric?: string | null;
  style?: PopupCellStyle | null;
  assigned_popup_id?: number | null;
  inspectable?: boolean;
}

export interface PopupPageLayout {
  id: string;
  title: string;
  path?: string;
  tab_id?: number;
  rows: number;
  cols: number;
  background?: string | null;
  layout?: {
    col_width?: number;
    row_height?: number;
    col_widths?: number[];
    row_heights?: number[];
  };
  panels?: PopupPanelMeta[];
  cells: PopupCellLayout[];
}

export type PopupTabsPlacement = 'top_left' | 'left_top' | 'bottom_left';

export interface PopupDetailDto {
  popup_id: number;
  name: string;
  source: string;
  is_hud: boolean;
  was_encrypted: boolean;
  tabs_placement?: PopupTabsPlacement;
  group_tabs_placement?: Record<string, PopupTabsPlacement>;
  tab_dividers_before?: string[];
  theme?: {
    bg?: string;
    surface?: string;
    text?: string;
    accent?: string;
  };
  pages: PopupPageLayout[];
}

export type RawCellKind =
  | { kind: 'empty' }
  | { kind: 'text'; text: string; text_kind?: 'plain' | 'nickname' | 'cash_win_rate' }
  | {
      kind: 'bound_stat';
      stat_key: string;
      display?: string | null;
      display_metric?: string | null;
      ev_street?: string | null;
      omit_unit?: boolean;
    }
  | {
      kind: 'filter_stat';
      filter_id: number;
      filter_name?: string | null;
      resolved: boolean;
    }
  | {
      kind: 'expression_stat';
      expression_id: number;
      expression_name?: string | null;
      formula?: string | null;
      dependency_filter_ids?: number[];
      resolved: boolean;
    }
  | { kind: 'derived'; spec: unknown }
  | { kind: 'hands_counter'; filter_id: number }
  | {
      kind: 'badge';
      name: string;
      text?: string | null;
      image_file_name?: string | null;
      formula?: string | null;
    }
  | { kind: 'postflop_diagram' | 'preflop_diagram' | 'system_stat' | 'notes_icon'; [k: string]: unknown };

export interface RawPopupCell {
  panel_idx?: number;
  row: number;
  col: number;
  row_span: number;
  col_span: number;
  label?: string | null;
  content: RawCellKind;
  style: PopupCellStyle;
  color_ranges_dependency_id?: number | null;
  assigned_popup_id?: number | null;
  display_options?: Record<string, unknown> | null;
}

export interface RawPopupPage {
  id: string;
  title: string;
  path: string;
  tab_id: number;
  rows: number;
  cols: number;
  background?: string | null;
  theme?: Record<string, unknown> | null;
  layout?: {
    col_width?: number;
    row_height?: number;
    col_widths?: number[];
    row_heights?: number[];
  } | null;
  panels?: PopupPanelMeta[];
  cells: RawPopupCell[];
}

export interface RawPopupLayout {
  source_format: string;
  id: string;
  source_id?: number | null;
  name: string;
  description?: string | null;
  is_hud?: boolean;
  was_encrypted?: boolean;
  layout_version?: number;
  tabs_placement?: PopupTabsPlacement;
  group_tabs_placement?: Record<string, PopupTabsPlacement>;
  tab_dividers_before?: string[];
  pages: RawPopupPage[];
  filters?: Record<string, unknown>;
  expressions?: Record<string, unknown>;
  sub_popups?: Record<string, unknown>;
}

export interface RawPopupResponse {
  popup_id: number;
  name: string;
  source: string;
  theme: Record<string, unknown>;
  popup: RawPopupLayout;
  has_embedded_h2n_defs: boolean;
}

export interface UpsertPopupRequest {
  popup: RawPopupLayout;
  name?: string | null;
  source?: string | null;
  theme?: Record<string, unknown> | null;
  h2n_source_popup_ids?: number[];
}

export interface UpsertPopupResponse {
  popup: PopupSummaryDto;
  warnings: string[];
}

export interface EvaluatedCellDto {
  stat_id: string | null;
  actions: number;
  opps: number;
  value: number | null;
  pct: number | null;
  display: string;
  no_data: boolean;
  min_sample: number;
  below_min_sample: boolean;
  color: string | null;
  net_bb_total: number;
  ev_net_bb_total: number | null;
  ev_from_node_bb_total: number | null;
  ev_from_node_bb_per_action: number | null;
  net_from_node_bb_total?: number;
  net_from_node_bb_per_action?: number | null;
  bb_per_100: number | null;
  ev_bb_per_100: number | null;
  inspectable: boolean;
}

export interface PopupEvaluateResponse {
  popup_id: number;
  eval_ms: number;
  subject_label: string;
  total_hands: number;
  unique_hands?: number | null;
  player_hands?: number | null;
  ev_backfill_pending?: boolean;
  cells: Record<string, EvaluatedCellDto>;
}

/* 6. Stats Catalog, 1-Click Cell Inspector & Live Stat Builder */
export interface StatCatalogItem {
  id: string;
  group: string;
  kind: string;
  scope: string;
  value_mode: string;
  description: string;
}

export interface StatCatalogResponse {
  stats: StatCatalogItem[];
  numeric_fields: string[];
}

export interface StatSummaryDto {
  stat_id: string;
  actions: number;
  opps: number;
  value: number | null;
  pct: number | null;
  display: string;
  no_data: boolean;
  net_bb_total: number;
  ev_net_bb_total: number | null;
  ev_from_node_bb_total: number | null;
  ev_from_node_bb_per_action: number | null;
  net_from_node_bb_total?: number;
  net_from_node_bb_per_action?: number | null;
  bb_per_100: number | null;
  ev_bb_per_100: number | null;
  won_any_pot: number;
  went_to_sd: number;
  won_at_sd: number;
  ev_pending?: boolean;
}

export interface FcrDto {
  fold: number;
  call: number;
  raise: number;
  total: number;
  fold_pct: number | null;
  call_pct: number | null;
  raise_pct: number | null;
}

export interface BxDto {
  bet: number;
  check: number;
  total: number;
  bet_pct: number | null;
  check_pct: number | null;
}

export interface StrengthBarSegmentDto {
  slot: number;
  key: string;
  label: string;
  color: string;
  is_weak: boolean;
  count: number;
  pct: number;
}

export interface SizingBucketDto {
  index: number;
  label: string;
  lo_bp: number;
  hi_bp: number | null;
  count: number;
  opps?: number;
  action_pct?: number | null;
  share_of_street: number | null;
  share_of_opps: number | null;
  ev_from_node_bb_sum: number | null;
  ev_from_node_bb_mean: number | null;
  net_bb_sum: number;
  mean_size_bp: number | null;
  min_size_bp: number | null;
  max_size_bp: number | null;
  known_strength_count: number;
  weak_pct: number | null;
  strength_segments: StrengthBarSegmentDto[];
  next_villain_fcr: FcrDto;
  next_hero_fcr: FcrDto;
  next_hero_bx: BxDto;
}

export interface SizingHistogramDto {
  basis: SizingBasis;
  is_facing_bet?: boolean;
  total_sized_actions: number;
  total_opps: number;
  allin_count: number;
  mean_size_bp: number | null;
  min_size_bp: number | null;
  max_size_bp: number | null;
  buckets: SizingBucketDto[];
}

export interface MatrixCellDto {
  combo_index: number;
  label: string;
  opps: number;
  actions: number;
  fold: number;
  check: number;
  call: number;
  bet_raise: number;
  allin: number;
  action_pct: number | null;
  ev_bb_sum: number | null;
  ev_bb_mean: number | null;
  action_ev_bb_mean?: number | null;
  miss_ev_bb_mean?: number | null;
  net_bb_sum: number;
}

export interface RangeMatrixDto {
  known_hands: number;
  unknown_hands: number;
  cells: MatrixCellDto[];
}

export interface PostflopCategoryRowDto {
  category: PostflopCategory;
  label: string;
  count: number;
  actions: number;
  fold: number;
  check: number;
  call: number;
  bet_raise: number;
  allin: number;
  action_pct: number | null;
  ev_bb_sum: number | null;
  ev_bb_mean: number | null;
  action_ev_bb_mean?: number | null;
  miss_ev_bb_mean?: number | null;
  net_bb_sum: number;
}

export interface PostflopCategoriesDto {
  classified_count: number;
  unclassified_count: number;
  categories: PostflopCategoryRowDto[];
}

export interface HandStripActionDto {
  code: string;
  kind: 'fold' | 'check' | 'call' | 'bet' | 'raise' | 'allin';
  is_hero: boolean;
  eff_bb?: number | null;
  is_allin?: boolean;
}

export interface HandStripStreetDto {
  street: 'preflop' | 'flop' | 'turn' | 'river' | string;
  cards?: string[];
  pot_bb?: number | null;
  actions: HandStripActionDto[];
}

export interface DrilldownHandDto {
  hand_uid: number;
  player_id: number;
  player_name: string;
  timestamp_utc: number;
  room: Room;
  position: string;
  hole_cards: string[];
  board_cards: string[];
  combo_label: string | null;
  postflop_category: PostflopCategory | null;
  street: string;
  action: string;
  sizing_bp: number | null;
  net_bb: number;
  ev_net_bb: number | null;
  ev_from_node_bb: number | null;
  is_action: boolean;
  timeline?: HandStripStreetDto[];
}

export interface PostflopDiagramClassDto {
  slot: number;
  key: string;
  label: string;
  color: string;
  is_weak: boolean;
  count: number;
  share_pct: number | null;
  ev_from_node_bb_sum: number | null;
  ev_from_node_bb_mean: number | null;
  net_bb_sum: number;
  net_bb_mean: number | null;
}

export interface PostflopDiagramDto {
  classified_count: number;
  unclassified_count: number;
  classes: PostflopDiagramClassDto[];
}

export interface ExtendedStatDto {
  won_hand_pct: number | null;
  won_hand_cases: number;
  went_to_sd_pct: number | null;
  went_to_sd_cases: number;
  won_at_sd_pct: number | null;
  won_at_sd_cases: number;
  known_strength_count: number;
  weak_pct: number | null;
  weak_ev_bb_mean: number | null;
  strength_segments: StrengthBarSegmentDto[];
  next_villain_fcr: FcrDto;
  next_hero_fcr: FcrDto;
  next_hero_bx: BxDto;
}

export interface StatsInspectRequest {
  popup_id?: number | null;
  stat_id: string;
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  hand_set?: HandSet;
  minus_stat_id?: string | null;
  minus_hand_set?: HandSet | null;
  sizing_basis?: SizingBasis;
  bucket_index?: number | null;
  bucket_indices?: number[] | null;
  combo_169?: number | null;
  combo_label?: string | null;
  combo_169s?: number[] | null;
  combo_labels?: string[] | null;
  postflop_category?: PostflopCategory | null;
  hand_class_slot?: number | null;
  hand_class_slots?: number[] | null;
  limit?: number;
  offset?: number;
  only_with_hole_cards?: boolean;
  is_facing_bet?: boolean | null;
  hands_only?: boolean;
}

export interface ExpressionComponentDto {
  stat_id: string;
  label: string;
  display: string;
  value: number | null;
  actions: number;
  opps: number;
  no_data: boolean;
}

export interface StatsInspectResponse {
  stat_scope: 'preflop' | 'flop' | 'turn' | 'river' | 'postflop' | 'hand' | 'any' | 'expression';
  stat_skipped?: boolean;
  stat: StatSummaryDto;
  extended: ExtendedStatDto;
  histograms: SizingHistogramDto[];
  matrix: RangeMatrixDto;
  categories: PostflopCategoriesDto;
  postflop_diagram: PostflopDiagramDto;
  hands: {
    stat_id: string;
    set: HandSet;
    minus_stat_id: string | null;
    resolved_dependency_stats: string[];
    total_count: number;
    total_is_lower_bound?: boolean;
    limit: number;
    offset: number;
    items: DrilldownHandDto[];
    ev_pending?: boolean;
  };
  expression_formula?: string | null;
  expression_components?: ExpressionComponentDto[];
  ev_pending?: boolean;
}

export interface HandPreviewItemDto {
  hand_uid: number;
  room?: string;
  game_type?: string;
  position: string;
  player_name: string;
  hole_cards: string[];
  board_cards: string[];
  pot_bb?: number;
  net_bb: number | null;
  action?: string | null;
  sizing_bp?: number | null;
  timestamp_utc?: number;
  target_player_id?: number | null;
  alias_id?: number | null;
}

export interface HandBookmarkFolderDto {
  folder_id: number;
  name: string;
  color: string;
  count: number;
  created_at: number;
  updated_at: number;
}

export interface HandBookmarkDto {
  hand_uid: number;
  target_player_id: number | null;
  note: string;
  folder_id: number | null;
  folder_name: string | null;
  created_at: number;
  updated_at: number;
}

export interface StarredHandIdsResponse {
  count: number;
  total_all: number;
  unfiled_count: number;
  folders: HandBookmarkFolderDto[];
  items: HandBookmarkDto[];
}

export interface StarredHandItemDto {
  hand_uid: number;
  target_player_id: number | null;
  note: string;
  folder_id: number | null;
  folder_name: string | null;
  created_at: number;
  updated_at: number;
  room: string;
  game_type: string;
  format: string;
  buyin_cents: number;
  buyin_currency: string;
  buyin_known: boolean;
  buyin_usd_cents: number | null;
  position: string;
  player_name: string;
  hole_cards: string[];
  board_cards: string[];
  pot_bb: number;
  net_bb: number;
  timestamp_utc: number;
}

export interface StarredHandsListResponse {
  total: number;
  total_all: number;
  unfiled_count: number;
  folders: HandBookmarkFolderDto[];
  stale_count: number;
  items: StarredHandItemDto[];
}

export interface StarredHandUpsertResponse {
  bookmark: HandBookmarkDto;
  total_starred: number;
}

export interface StarredFoldersListResponse {
  total_all: number;
  unfiled_count: number;
  folders: HandBookmarkFolderDto[];
}

export interface StarredFolderMutationResponse {
  folder: HandBookmarkFolderDto;
  total_all: number;
  unfiled_count: number;
  folders: HandBookmarkFolderDto[];
}

export interface DeleteStarredFolderResponse {
  deleted: boolean;
  total_all: number;
  unfiled_count: number;
  folders: HandBookmarkFolderDto[];
}

export interface MoveStarredHandsResponse {
  moved: number;
  total_all: number;
  unfiled_count: number;
  folders: HandBookmarkFolderDto[];
}

export interface StarredHandsRawResponse {
  count: number;
  missing: number;
  text: string;
}

export interface HandListPager {
  /** 0-based server offset corresponding to the first loaded hand in the viewer list. */
  baseOffset: number;
  /** Next raw server offset to request on loadMore (tracks server items, not deduplicated uids). */
  nextOffset: number;
  totalCount: number;
  totalIsLowerBound?: boolean;
  hasMore: boolean;
  pageSize: number;
  loadMore: (nextOffset: number) => Promise<{
    uids: number[];
    previews: HandPreviewItemDto[];
    fetchedRawCount: number;
    totalCount: number;
    totalIsLowerBound?: boolean;
    hasMore: boolean;
  }>;
}

export type OpenHandFn = (
  handUid: number,
  handList: number[],
  previews?: HandPreviewItemDto[],
  targetPlayerId?: number | null,
  pager?: HandListPager | null,
  aliasId?: number | null
) => void;

export interface SizeRangeSpec {
  min_bp?: number | null;
  max_bp?: number | null;
  basis?: SizingBasis | null;
}

export interface PlainStatPreviewSpec {
  id: string;
  description?: string;
  scope: 'Preflop' | 'Flop' | 'Turn' | 'River' | 'Postflop' | 'AnyStreet' | 'Hand';
  positions?: string[];
  villain_positions?: string[];
  opener_positions?: string[];
  aggressor_positions?: string[];
  pot_types?: string[];
  ip_mode?: 'any' | 'ip' | 'oop';
  players_mode?: 'any' | 'hu' | 'multiway';
  line_dsl?: string;
  line_street?: 'pre' | 'flop' | 'turn' | 'river' | null;
  line_anchor?: 'Prefix' | 'Suffix' | 'Exact' | 'Contains' | 'Subsequence';
  cross_street?: boolean;
  field_comparisons?: string[];
  action_kinds?: string[];
  sizing_basis?: SizingBasis;
  min_size_bp?: number | null;
  max_size_bp?: number | null;
  size_ranges_bp?: SizeRangeSpec[];
  only_allin?: boolean;
  exclude_allin?: boolean;
  is_pfa?: boolean | null;
  unopened?: boolean | null;
  open_first_in?: boolean | null;
  aggr_is_pfa?: boolean | null;
  hero_prev_on_street?: string | null;
  facing_allin?: boolean | null;
  raise_available?: boolean | null;
  raise_nonallin_available?: boolean | null;
  has_hole_cards?: boolean | null;
  game_format?: 'any' | 'cash' | 'mtt' | 'pko';
  board_textures?: string[];
  board_textures_mode?: 'all' | 'any';
  exclude_board_textures?: string[];
  hand_classes?: string[];
  hand_classes_mode?: 'any' | 'all';
  exclude_hand_classes?: string[];
  combo_ranges?: string[];
  exclude_combo_ranges?: string[];
}

export interface UpsertCustomStatRequest {
  stat_id: string;
  name?: string | null;
  kind: 'plain' | 'expression';
  group?: string | null;
  plain?: PlainStatPreviewSpec | null;
  expression?: { id?: string; formula: string } | null;
}

export interface AddStatToPopupRequest {
  popup_id?: number | null;
  new_popup_name?: string | null;
  page_id?: string | null;
  new_page_title?: string | null;
  stat_id: string;
  label?: string | null;
  metric?: string | null;
}

export interface AddStatToPopupResponse {
  popup_id: number;
  popup_name: string;
  page_id: string;
  page_title: string;
  row: number;
  stat_id: string;
  already_present: boolean;
}

export interface StatsPreviewRequest {
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  mode: 'plain' | 'expression';
  plain?: PlainStatPreviewSpec | null;
  expression?: { id: string; formula: string } | null;
  sample_limit?: number;
}

export interface StatsPreviewResponse {
  eval_ms: number;
  stat: StatSummaryDto;
  is_expression?: boolean;
  expression_components?: ExpressionComponentDto[];
  action_hands: DrilldownHandDto[];
  miss_hands: DrilldownHandDto[];
  action_total: number;
  miss_total: number;
  ev_pending?: boolean;
}

/* 7. Hand Viewer (H2N Plain + Visual Table Replayer + Raw HH) */
export interface HandSeatDto {
  seat_idx: number;
  seat_no: number;
  player_id: number;
  player_name: string;
  position: string;
  starting_stack: number;
  starting_stack_bb: number;
  bounty: number;
  knockout?: number;
  hole_cards: string[];
  net: number;
  net_bb: number;
  ev_net: number | null;
  ev_net_bb: number | null;
  ev_diff_bb: number | null;
  went_to_sd: boolean;
  won_at_sd: boolean;
  won_any_pot: boolean;
  is_hero: boolean;
  is_target: boolean;
  live_stats: {
    hands: number;
    vpip_pct: number | null;
    pfr_pct: number | null;
    game_type?: string | null;
    stats_unavailable?: boolean;
    stats_status?: string | null;
  } | null;
}

export interface HandStepDto {
  step_index: number;
  street: Street;
  actor_seat_idx: number;
  actor_seat_no: number;
  actor_name: string;
  actor_position: string;
  action: string;
  action_color_kind: ActionColorKind;
  action_num_on_street: number;
  amount: number;
  amount_bb: number;
  total_street_bet: number;
  total_street_bet_bb: number;
  effective_amount: number;
  pot_before: number;
  pot_before_bb: number;
  pot_after: number;
  pot_after_bb: number;
  street_initial_pot: number;
  pot_pct: number | null;
  own_stack_before: number;
  own_stack_before_bb: number;
  own_stack_after: number;
  own_stack_after_bb: number;
  eff_stack_at_decision: number;
  eff_stack_at_decision_bb: number;
  eff_stack_vpiped_bb: number;
  actor_invested_before_bb: number;
  time_ms: number;
  is_allin: boolean;
  is_strict_allin: boolean;
  is_h2n_allin: boolean;
  is_ip_all: boolean;
  is_oop_all: boolean;
  board_idx: number;
  active_players_with_chips: number;
  players_in_pot: number;
}

export type PlainStreetItem =
  | { kind: 'collapsed_folds'; count: number; positions: string[] }
  | {
      kind: 'action';
      step_index: number;
      actor_position: string;
      actor_name: string;
      is_target: boolean;
      action: string;
      action_label: string;
      action_color_kind: ActionColorKind;
      amount: number;
      amount_bb: number;
      pot_pct: number | null;
      is_allin: boolean;
    };

export interface PlainStreetDto {
  street: string;
  title: string;
  players_count: number;
  initial_pot: number;
  initial_pot_bb: number;
  board_cards: string[];
  items: PlainStreetItem[];
}

export interface PlainWinnerDto {
  seat_no: number;
  position: string;
  player_name: string;
  collected: number;
  collected_bb: number;
  board_idx: number;
  hole_cards: string[];
}

export interface PlainShowdownDto {
  seat_no?: number;
  position?: string;
  player_name: string;
  hole_cards: string[];
  net_bb?: number;
}

export interface PlainAllinEvDto {
  player_name: string;
  position?: string;
  net_bb: number;
  ev_net_bb: number | null;
  ev_diff_bb: number | null;
}

export interface HandDetailResponse {
  hand_uid: number;
  db_uuid?: string | null;
  room_hand_id?: string | null;
  room: Room;
  game_type: GameType;
  format: GameFormat;
  currency: Currency;
  currency_symbol: string;
  timestamp_utc: number;
  table_max: number;
  n_players: number;
  button_seat: number;
  sb: number;
  bb: number;
  ante: number;
  straddle: number;
  buyin_cents: number;
  bounty_pool_cents: number;
  buyin_currency?: Currency;
  buyin_currency_symbol?: string;
  buyin_usd_cents?: number;
  buyin_known?: boolean;
  tournament_id?: string | null;
  tournament_title?: string | null;
  tournament_buyin_raw?: string | null;
  tournament_level?: number;
  rake: number;
  splash: number;
  total_pot: number;
  total_pot_bb: number;
  flags: {
    is_rit: boolean;
    is_two_boards: boolean;
    is_straddle: boolean;
    is_bomb_pot: boolean;
    is_pko: boolean;
    has_allin_equity: boolean;
    has_timings: boolean;
  };
  allin_ev_unavailable_reason?: string | null;
  boards: string[][];
  board_texture_labels: string[];
  seats: HandSeatDto[];
  steps: HandStepDto[];
  plain_view: {
    header_line: string;
    streets: PlainStreetDto[];
    result: {
      total_pot: number;
      total_pot_bb: number;
      rake: number;
      splash: number;
      winners: PlainWinnerDto[];
      showdown: PlainShowdownDto[];
      allin_ev: PlainAllinEvDto[];
    };
    plain_text: string;
  };
  has_raw_text?: boolean;
  raw_text: string | null;
  export_hh?: string;
  ev_pending?: boolean;
}

export interface PopupStatPageDto {
  id: string;
  title: string;
  path: string;
  stat_count: number;
}

export interface PopupStatItemDto {
  stat_id: string;
  label: string;
  raw_label: string;
  kind: 'plain' | 'expression';
  page_id: string;
  page_title: string;
  cell_id: string;
  formula?: string;
  source_popup_id?: number;
  source_popup_name?: string;
}

export interface PopupStatsSearchResponse {
  popup_id: number;
  popup_name: string;
  total_stats: number;
  total_matching: number;
  pages: PopupStatPageDto[];
  stats: PopupStatItemDto[];
}

export interface GlobalPopupStatsSearchResponse {
  total_matching: number;
  stats: PopupStatItemDto[];
}

/* 8. Research & Scripts Hub */
export interface ResearchCompareSubjectReq {
  id: string;
  label?: string;
  spec: SubjectSpec;
}

export interface ResearchCompareStatReq {
  stat_id: string;
  popup_id?: number | null;
  label?: string;
  min_sample?: number | null;
  decimals?: number;
}

export interface ResearchCompareRequest {
  title?: string;
  subjects: ResearchCompareSubjectReq[];
  stats: ResearchCompareStatReq[];
  popup_ids?: number[];
  reference_subject_id?: string | null;
  filter?: FilterSpec | null;
  max_sample_hands?: number;
  transposed?: boolean;
  save?: boolean;
  folder?: string;
}

export interface ResearchCompareCellDto {
  stat_id: string;
  actions: number;
  opps: number;
  value: number | null;
  display: string;
  ev_from_node_bb_total: number | null;
  ev_from_node_bb_mean: number | null;
  net_bb_total: number;
  net_bb_mean: number | null;
  below_min_sample: boolean;
  sample_hand_uids: number[];
}

export interface ResearchCompareSummaryDto {
  n: number;
  sum: number;
  mean: number | null;
  min: number | null;
  max: number | null;
  std_dev: number | null;
}

export interface ResearchCompareRowDto {
  stat_id: string;
  label: string;
  min_sample: number | null;
  by_subject: Record<string, ResearchCompareCellDto>;
  deltas_vs_reference: Record<string, number | null>;
  summary: ResearchCompareSummaryDto;
}

export interface ResearchComparePayloadDto {
  kind: string;
  title: string;
  db_snapshot_sig: string;
  reference_subject_id: string | null;
  subjects: Array<[string, string]>;
  rows: ResearchCompareRowDto[];
}

export interface ResearchCompareResponse {
  eval_ms: number;
  saved_run_id: number | null;
  db_uuid?: string;
  db_snapshot_sig?: string;
  payload: ResearchComparePayloadDto;
}

export interface ResearchRunSummary {
  run_id: number;
  title: string;
  kind: string;
  script_path: string | null;
  script_hash: string | null;
  params: Record<string, unknown>;
  folder: string;
  created_at: number;
  db_uuid?: string | null;
  current_db_uuid?: string | null;
  db_snapshot_sig?: string | null;
  is_stale?: boolean;
}

export interface ResearchRunDetail extends ResearchRunSummary {
  payload: Record<string, unknown>;
  current_db_snapshot_sig?: string;
  is_stale?: boolean;
}

export interface SaveResearchRunRequest {
  title: string;
  kind: string;
  folder?: string;
  expected_db_uuid?: string | null;
  params?: Record<string, unknown>;
  payload?: unknown;
  pot_report?: PotReportResult;
  pots_request?: PotsReportRequest;
}

export interface ResearchPresetDto {
  preset_id: number;
  name: string;
  kind: 'script' | 'compare_matrix' | 'pots_report' | 'pots_spot' | string;
  script_path: string;
  params: Record<string, unknown>;
  description: string;
  folder: string;
  has_embedded_code: boolean;
  script_exists: boolean;
  embedded_code_sha256?: string | null;
  embedded_code_trusted?: boolean;
  created_at: number;
  updated_at: number;
}

export interface ResearchPresetCodeResponse {
  preset_id: number;
  name: string;
  script_path: string;
  default_args?: string[];
  sha256: string;
  trusted: boolean;
  script_code: string;
}

export interface UpsertResearchPresetRequest {
  name: string;
  kind?: 'script' | 'compare_matrix' | 'pots_report' | 'pots_spot';
  script_path?: string;
  params?: Record<string, unknown>;
  description?: string;
  folder?: string;
  embed_script_code?: boolean;
}

export type ResearchFolderScope = 'presets' | 'runs' | 'spots' | 'aliases' | 'cohorts';

export interface ResearchFoldersResponse {
  scope: ResearchFolderScope;
  folders: string[];
}

export interface PortableResearchReport {
  format: string;
  exported_at: number;
  title: string;
  kind: string;
  folder: string;
  script_path: string;
  params: Record<string, unknown>;
  payload: Record<string, unknown>;
}

export type TriFilter = 'any' | 'only' | 'exclude';
export type FlopPlayersFilter = 'any' | 'hu' | 'three_way' | 'multiway';
export type PotReportStackBasis = 'effective' | 'own';
export type PotTypeFilter = 'unopened' | 'limped' | 'srp' | 'three_bet' | 'four_bet_plus' | 'bvb';
export type StasFilterTag = 'net_2_13' | 'net_13_30' | 'net_gt_30' | 'way3_flop' | 'allin_pf' | 'bust';
export type PotHandsSort =
  | 'won_desc'
  | 'lost_asc'
  | 'chips_desc'
  | 'chips_asc'
  | 'pot_desc'
  | 'pot_asc'
  | 'ev_bb_desc'
  | 'ev_bb_asc'
  | 'ev_diff_desc'
  | 'ev_diff_asc'
  | 'date_desc'
  | 'date_asc'
  | 'stack_desc'
  | 'stack_asc'
  | 'invested_desc'
  | 'invested_asc';

export type HandStrengthStreet = 'last' | 'flop' | 'turn' | 'river';

export type PotBucketDrill =
  | { kind: 'position'; position: string }
  | { kind: 'stack_bucket'; min_bb?: number | null; max_bb?: number | null }
  | { kind: 'pot_bucket'; min_bb?: number | null; max_bb?: number | null }
  | { kind: 'stas_tag'; tag: StasFilterTag }
  | { kind: 'pot_type_row'; key: string }
  | { kind: 'hand_strength'; slot: number | null; street: HandStrengthStreet }
  | { kind: 'battle_royale_stage'; key: string };

export interface PotHandsPageResult {
  eval_ms: number;
  total_count: number;
  offset: number;
  limit: number;
  has_more: boolean;
  items: PotTopHand[];
}

export interface PotsReportHandUidsResponse {
  eval_ms: number;
  total_count: number;
  hand_uids: number[];
}
export type NetThresholdScope = 'whole_hand' | 'postflop';

export interface PotReportSections {
  summary: boolean;
  by_position: boolean;
  by_stack: boolean;
  by_pot_size: boolean;
  by_pot_type: boolean;
  by_stas_filters: boolean;
  by_hand_strength?: boolean;
  by_br_stage?: boolean;
  top_hands: boolean;
}

export interface PotsReportRequest {
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  stack_basis?: PotReportStackBasis;
  min_stack_bb?: number | null;
  max_stack_bb?: number | null;
  min_stage_x?: number | null;
  max_stage_x?: number | null;
  stack_edges_bb?: number[];
  min_pot_bb?: number | null;
  max_pot_bb?: number | null;
  pot_edges_bb?: number[];
  net_scope?: NetThresholdScope;
  min_won_bb?: number | null;
  min_lost_bb?: number | null;
  min_abs_net_bb?: number | null;
  min_invested_bb?: number | null;
  max_invested_bb?: number | null;
  pot_types?: PotTypeFilter[];
  flop_players?: FlopPlayersFilter;
  allin_preflop?: TriFilter;
  saw_flop?: TriFilter;
  went_to_sd?: TriFilter;
  vpip_only?: boolean;
  busted_only?: boolean;
  stas_tags?: StasFilterTag[];
  hand_strength_street?: HandStrengthStreet;
  spot_stat_spec?: Record<string, unknown> | null;
  spot_stat_match?: 'act' | 'opp' | null;
  sections?: PotReportSections;
  top_hands_limit?: number;
  max_bucket_sample_hands?: number;
  save?: boolean;
  title?: string;
  folder?: string;
  save_preset_name?: string;
  save_preset_folder?: string;
  save_preset_description?: string;
  initial_hands_sort?: PotHandsSort;
  initial_hands_limit?: number;
  initial_hands_drill?: PotBucketDrill | null;
}

export interface PotBucketRow {
  key: string;
  label: string;
  hands: number;
  net_bb: number;
  bb_per_100: number | null;
  ev_bb: number;
  ev_bb_per_100: number | null;
  sd_bb: number;
  nsd_bb: number;
  sd_bb_per_100?: number | null;
  nsd_bb_per_100?: number | null;
  is_cash?: boolean;
  net_money?: number | null;
  currency?: string | null;
  mean_pot_bb: number | null;
  max_pot_bb: number | null;
  mean_invested_bb: number | null;
  won_hands: number;
  lost_hands: number;
  win_pct: number | null;
  vpip_pct: number | null;
  pfr_pct: number | null;
  saw_flop_pct: number | null;
  wtsd_pct: number | null;
  wwsf_pct: number | null;
  min_net_bb: number | null;
  max_net_bb: number | null;
  std_dev_bb: number | null;
  sample_hand_uids: number[];
}

export interface PotTopHand {
  hand_uid: number;
  player_id?: number;
  seat_idx?: number;
  timestamp_utc: number;
  position: string;
  hole_cards: string[];
  board: string[];
  pot_bb: number;
  net_bb: number;
  ev_bb: number;
  postflop_net_bb: number;
  invested_bb: number;
  stack_bb: number;
  pot_type: string;
  players_on_flop: number;
  allin_preflop: boolean;
  went_to_sd: boolean;
  busted: boolean;
  bb_units: number;
  sb_units?: number;
  ante_units?: number;
  net_units?: number;
  pot_units?: number;
  currency?: string;
  buyin_cents?: number;
  buyin_usd_cents?: number;
  buyin_currency?: string;
  buyin_known?: boolean;
  room_id: number;
  game_format: number;
}

export interface MttEntrySlice {
  n: number;
  hands?: number;
  bb_per_100?: number | null;
  ev_bb_per_100?: number | null;
  nsd_bb_per_100?: number | null;
  mean_start_stack_bb: number | null;
  late_reg_pct: number | null;
  late_reg_count: number;
  min_start_stack_bb: number | null;
  max_start_stack_bb: number | null;
  std_dev_bb: number | null;
  sample_hand_uids: number[];
}

export interface MttTournamentRow {
  tournament_hash: string;
  room_id: number;
  room: string;
  game_format: number;
  player_id?: number;
  player_name?: string;
  title?: string | null;
  buyin_cents: number;
  buyin_usd_cents: number;
  buyin_currency: string;
  buyin_known: boolean;
  first_ts: number;
  last_ts: number;
  hands: number;
  entries: number;
  reentries: number;
  start_stack_bb: number | null;
  max_stack_bb: number | null;
  min_bb_units: number;
  max_bb_units: number;
  net_bb: number;
  ev_bb: number;
  first_hand_uid: number;
  last_hand_uid: number;
  late_hand_uid: number;
}

export interface MttEntriesSummary {
  late_reg_threshold_bb: number;
  unique_tournaments: number;
  tournaments_with_reentry: number;
  total_reentries: number;
  total_entries: number;
  reentry_tourney_pct: number | null;
  reentry_rate_pct: number | null;
  avg_bullets: number | null;
  continuity_pct: number | null;
  missing_tournament_id_hands: number;
  needs_backfill: boolean;
  limit_exceeded?: boolean;
  hand_limit?: number;
  initial_entries: MttEntrySlice;
  reentries: MttEntrySlice;
  all_entries: MttEntrySlice;
  tournaments?: MttTournamentRow[];
  total_tournaments_count?: number;
}

export interface PotReportResult {
  subject_label: string;
  eval_ms: number;
  scanned_hands: number;
  matched_hands: number;
  stack_edges_bb: number[];
  pot_edges_bb: number[];
  summary: PotBucketRow;
  by_position: PotBucketRow[];
  by_stack: PotBucketRow[];
  by_pot_size: PotBucketRow[];
  by_pot_type: PotBucketRow[];
  by_stas_filters: PotBucketRow[];
  by_hand_strength?: PotBucketRow[];
  by_br_stage?: PotBucketRow[];
  top_won: PotTopHand[];
  top_lost: PotTopHand[];
  largest_pots: PotTopHand[];
  biggest_ev_diff: PotTopHand[];
  mtt_entries?: MttEntriesSummary | null;
}

export interface AutoImportFolderConfig {
  id: string;
  path: string;
  label: string;
  enabled: boolean;
  target_db_path: string | null;
  store_raw_text: boolean;
  rename_hero_to: string | null;
}

export interface AutoImportConfig {
  enabled: boolean;
  poll_interval_secs: number;
  folders: AutoImportFolderConfig[];
}

export interface FolderRuntimeStats {
  exists: boolean;
  last_scan_at: number | null;
  last_import_at: number | null;
  hands_inserted: number;
  hands_deduped: number;
  cards_merged: number;
  files_processed: number;
  last_error: string | null;
  notice?: string | null;
}

export interface AutoImportRuntimeDto {
  scanning: boolean;
  last_scan_at: number | null;
  last_import_at: number | null;
  session_hands_inserted: number;
  session_hands_deduped: number;
  session_cards_merged: number;
  session_files_processed: number;
  last_error: string | null;
  revision: number;
  folder_stats: Record<string, FolderRuntimeStats>;
}

export interface AutoImportStatusResponse {
  config: AutoImportConfig;
  status: AutoImportRuntimeDto;
  active_db_path: string | null;
}

export interface AutoImportScanNowResponse {
  ran: boolean;
  skipped_reason: string | null;
  hands_inserted: number;
  hands_deduped: number;
  cards_merged: number;
  files_processed: number;
  status: AutoImportRuntimeDto;
}

export interface DetectedRoomFolderDto {
  path: string;
  label: string;
  room_hint: string;
  already_added: boolean;
  suggests_hero_rename: boolean;
}

export interface PotsReportResponse {
  eval_ms: number;
  saved_run_id?: number | null;
  saved_preset?: ResearchPresetDto | null;
  db_uuid?: string;
  db_snapshot_sig?: string;
  resolved_subject_hash?: string;
  report: PotReportResult;
  initial_hands?: PotHandsPageResult | null;
}

export interface ScriptRunResponse {
  exit_code: number;
  success: boolean;
  duration_ms: number;
  stdout: string;
  stderr: string;
  new_runs: ResearchRunSummary[];
  saved_preset?: ResearchPresetDto | null;
}

/* 9. AntiFraud & Player Marks */
export interface AntiFraudProfileSummary {
  id: string;
  name: string;
  description: string;
  min_hands_default: number;
  room?: string | null;
  source_path?: string | null;
  layers: string[];
}

export interface AntiFraudReason {
  layer: string;
  rule_id: string;
  label: string;
  observed: number | null;
  threshold: string;
  sample: number;
  passed?: boolean;
  status?: string;
}

export interface AntiFraudRosterItem {
  player_id: number;
  room: Room;
  player_name: string;
  hands: number;
  vpip_pct: number | null;
  pfr_pct: number | null;
  bb_per_100: number | null;
  ev_bb_per_100: number | null;
  verdict: 'review' | 'watch' | 'vetoed' | 'clear';
  needs_review?: boolean;
  reduce_passed: boolean;
  prove_hits: number;
  veto_triggered: boolean;
  score: number | null;
  why?: string;
  reasons: AntiFraudReason[];
  evidence_hand_uids: number[];
  evidence_note?: string | null;
  mark: string | null;
  note: string | null;
}

export interface AntiFraudRunResponse {
  profile_id: string;
  profile_name: string;
  effective_rooms?: string[];
  profile_room_tag?: string | null;
  profile_sha256?: string;
  profile_json?: Record<string, unknown> | null;
  run_ms: number;
  evaluated_players: number;
  flagged_for_review: number;
  needs_review?: number;
  pool_summary: {
    n_players: number;
    mean_hands: number | null;
    min_hands: number | null;
    max_hands: number | null;
    sigma_hands: number | null;
  };
  roster: AntiFraudRosterItem[];
  saved_run_id?: number | null;
  db_uuid?: string;
  db_snapshot_sig?: string;
  roster_truncated_clear?: number;
}

export interface PortraitCube {
  stat_id: string;
  label: string;
  actions: number;
  opps: number;
  value: number | null;
  display: string;
  no_data: boolean;
  pool_mean: number | null;
  z_score: number | null;
}

export interface AntiFraudPortraitResponse {
  player_id: number;
  room: Room;
  player_name: string;
  hands: number;
  groups: Array<{
    group_id?: string;
    group: string;
    cubes: PortraitCube[];
  }>;
}

export interface SimilarityPair {
  player_a_id: number;
  player_a_name: string;
  player_b_id: number;
  player_b_name: string;
  overall_similarity: number | null;
  components: {
    pre_stats: number | null;
    pre_ranges: number | null;
    open_sizes: number | null;
    post_stats: number | null;
    post_sizes: number | null;
    post_by_hand: number | null;
  };
  chi2_stat: number | null;
  chi2_p_value: number | null;
  thinning_null_z: number | null;
  shared_tables: number | null;
  temporal_overlap_pct: number | null;
  h2h_hands: number | null;
  h2h_net_a_to_b_bb: number | null;
  h2h_transfer_std_dev_bb?: number | null;
  h2h_z_score?: number | null;
  h2h_p_value?: number | null;
  h2h_constant_transfer?: boolean;
  flags: string[];
}

export interface AntiFraudSimilarityResponse {
  run_ms: number;
  players_compared: number;
  pairs: SimilarityPair[];
  saved_run_id?: number | null;
  db_uuid?: string;
  db_snapshot_sig?: string;
}

export interface PlayerMarkDto {
  room: string;
  room_id: number;
  player_name: string;
  mark: string;
  note: string;
  updated_at: number;
  allow_ci_fallback?: boolean;
}

/* 10. Native Bulochka.gg Integration (Vychitka, 3-Model V7 Eval, Ask Bulochka) */
export interface BulochkaPlanDto {
  kind: string | null;
  name: string | null;
  expires_at: string | null;
  renews: boolean;
}

export interface BulochkaTrialDto {
  active: boolean;
  ask_models_allowed: string[];
  eval_left: number | null;
  daily_hands_limit: number | null;
  daily_hands_used: number | null;
  eval_per_hour_limit: number | null;
  neon_reward_status: 'locked_need_hands' | 'unlocked' | 'paused_budget' | 'spent' | string | null;
  neon_reward_hands_done: number | null;
  neon_reward_hands_need: number | null;
  neon_reward_credits: number | null;
  neon_reward_retry_after_s: number | null;
}

export interface BulochkaAskModelDto {
  id: string;
  label: string;
  label_ru: string | null;
  label_en: string | null;
  model?: string | null;
  model_label?: string | null;
  credits: number;
  efforts: string[];
}

export interface BulochkaLimitsDto {
  upload_max_files: number;
  upload_max_file_bytes: number;
  upload_max_hands: number;
  evaluate_price_hands: number;
  evaluate_min_age_minutes: number;
  evaluate_rate_per_minute: number;
}

export interface BulochkaAccountDto {
  hands_left: number | null;
  hands_held: number;
  eval_left: number | null;
  credits_balance: number | null;
  credits_held: number;
  coach_mode: boolean;
  plan: BulochkaPlanDto | null;
  trial: BulochkaTrialDto | null;
  ask_models: BulochkaAskModelDto[];
  limits: BulochkaLimitsDto;
  supports_me_endpoint: boolean;
}

export interface BulochkaStatusDto {
  connected: boolean;
  key_last4: string | null;
  base_url: string;
  ask_model: string;
  ask_effort: string;
  show_promo_without_key: boolean;
  account: BulochkaAccountDto | null;
  remote_error: string | null;
  keys_url: string;
  h2n5_onboard_url: string;
}

export interface StartBrowserAuthResponse {
  auth_url?: string;
  open_url?: string;
  callback_port: number;
  state: string;
}

export interface BulochkaModelVoteDto {
  model: string;
  fold: number;
  check: number;
  call: number;
  raise: number;
  allin: number;
  raise_size_pot: number | null;
  bins: number[] | null;
}

export interface BulochkaDecisionDto {
  street: string;
  pot_bb: number;
  to_call_bb: number;
  hero_action: string;
  models_consensus: string;
  zone: '<10%' | '10-20%' | 'ok' | string;
  hero_dec_index: number | null;
  hero_action_prob_avg: number | null;
  topic: string | null;
  decision: string | null;
  tournament_type: string | null;
  bounty: boolean | null;
  agree?: boolean | null;
  allin_eff?: boolean | null;
  models: BulochkaModelVoteDto[];
}

export interface BulochkaEvalPayload {
  hand_id: string;
  hero?: string | null;
  source: 'evaluate' | 'vychitka' | string;
  model_ver?: number;
  game_format?: string | null;
  stakes?: string | null;
  models_order?: string[];
  size_lo: number[];
  size_hi: number[];
  remote_room?: string | null;
  tournament_id?: string | null;
  tournament_name?: string | null;
  tournament_buyin?: string | null;
  decisions: BulochkaDecisionDto[];
}

export interface BulochkaHandEvalMeta {
  hand_uid: number;
  hero_player_id: number;
  source: string;
  worst_zone: string;
  primary_topic: string;
  primary_street: string;
  hero_dec_index: number;
  min_hero_prob: number;
  reviewed: boolean;
  starred: boolean;
  updated_at: number;
}

export interface BulochkaHandAskRecord {
  ask_id: string;
  hand_uid: number;
  hero_player_id: number;
  thread_id: string;
  model: string;
  effort: string;
  prompt_text: string;
  status: 'running' | 'done' | 'error' | string;
  answer_md: string;
  answered_by: string;
  price_credits: number;
  error_text: string;
  created_at: number;
  updated_at: number;
}

export interface HandEligibilityDto {
  is_mtt_nlh: boolean;
  is_supported_nlh?: boolean;
  game_format?: string | null;
  has_hero_cards: boolean;
  has_hero_decisions: boolean;
  hero_player_id: number | null;
  hero_nick: string | null;
  age_minutes: number;
  min_age_minutes: number;
  too_fresh_rta: boolean;
  can_evaluate: boolean;
  can_ask: boolean;
  reason: string | null;
}

export interface BulochkaHandStateResponse {
  hand_uid: number;
  db_uuid?: string;
  eligibility: HandEligibilityDto;
  eval: BulochkaEvalPayload | null;
  eval_meta: BulochkaHandEvalMeta | null;
  asks: BulochkaHandAskRecord[];
}

export interface BulochkaEvaluateHandResponse {
  hand_uid: number;
  cached_locally: boolean;
  charged: number;
  hands_left: number | null;
  eval: BulochkaEvalPayload;
}

export interface VychitkaSelectionRequest {
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  hand_uids?: number[];
  include_already_sent?: boolean;
  max_hands?: number | null;
  upload_name?: string | null;
  coach_player_name?: string | null;
}

export interface VychitkaPreviewResponse {
  subject_label: string;
  hero_player_id: number | null;
  hero_player_ids?: number[];
  hero_nick: string | null;
  total_scanned: number;
  eligible_mtt_nlh: number;
  eligible_mtt_hands?: number;
  eligible_cash_hands?: number;
  already_sent: number;
  already_in_cabinet?: number;
  new_to_send: number;
  skipped_non_mtt_or_plo: number;
  skipped_no_cards: number;
  skipped_rit: number;
  skipped_no_decision?: number;
  in_progress_hands?: number;
  active_uploads_count?: number;
  cabinet_covered_until?: string | null;
  cabinet_school_auto_upload?: boolean;
  cabinet_sync_required?: boolean;
  cabinet_total_hands?: number;
  cabinet_last_synced_at?: number;
  will_send: number;
  chunks_needed: number;
  warning: string | null;
  is_cabinet_owner?: boolean;
  known_cards_pct?: number | null;
}

export interface BulochkaCabinetState {
  role: string;
  target: string;
  label: string;
  school_auto_upload: boolean;
  total_hands: number;
  first_day: string | null;
  last_day: string | null;
  last_hand_at_ms: number | null;
  days: Record<string, number>;
  month_versions: Record<string, string>;
  synced_mistakes_total: number;
  last_synced_at: number;
  supports_cabinet_api: boolean;
}

export interface SyncCabinetResponse {
  ok: boolean;
  supports_cabinet_api: boolean;
  cabinet: BulochkaCabinetState;
  months_synced: number;
  uploads_synced: number;
  mistakes_fetched: number;
  mistakes_matched_local: number;
  hands_imported: number;
  mistakes_unmatched: number;
  evals_synced?: number;
  study_sets_pulled?: number;
  study_sets_pushed?: number;
}

export interface BulochkaUploadRecord {
  remote_upload_id: string;
  name: string;
  subject_label: string;
  hero_player_id: number;
  hero_nick: string;
  status: 'uploading' | 'queued' | 'running' | 'processing' | 'done' | 'error' | string;
  hands_sent: number;
  hands_parsed: number;
  mistakes_count: number;
  charged_hands: number;
  error_text: string;
  created_at: number;
  updated_at: number;
}

export interface StartVychitkaResponse {
  uploads: BulochkaUploadRecord[];
  hands_sent_total: number;
  chunks_created: number;
}

export interface TopicCountDto {
  topic: string;
  count: number;
}

export interface VychitkaMistakeCardDto {
  hand_uid: number;
  cabinet_hand_id?: string;
  hero_player_id: number;
  hero_name: string;
  position: string;
  hole_cards: string[];
  board_cards: string[];
  net_bb: number;
  timestamp_utc: number;
  worst_zone: string;
  primary_topic: string;
  primary_street: string;
  hero_dec_index: number;
  min_hero_prob: number;
  hero_action: string;
  models_consensus: string;
  pot_bb: number;
  reviewed: boolean;
  starred: boolean;
  has_ask?: boolean;
  format?: string | null;
  game_format?: string | null;
  stakes?: string | null;
  tournament_label?: string | null;
  eval: BulochkaEvalPayload;
}

export interface ListVychitkaMistakesResponse {
  total: number;
  unreviewed_total: number;
  items: VychitkaMistakeCardDto[];
  topics: TopicCountDto[];
}

export interface BulochkaBadgeRecord {
  hand_uid: number;
  worst_zone: string;
  primary_topic: string;
  min_hero_prob: number;
  reviewed: boolean;
  starred: boolean;
  has_ask: boolean;
}

export type StudySetMode = 'study_all' | 'mistakes';

export interface BulochkaStudySetRecord {
  set_id: string;
  name: string;
  mode: StudySetMode | string;
  subject_label: string;
  hero_player_id: number;
  alias_id: number | null;
  focus_street: string;
  stat_id: string;
  remote_upload_id: string;
  folder?: string;
  status: 'running' | 'queued' | 'processing' | 'uploading' | 'done' | 'cancelled' | 'error' | string;
  total_hands: number;
  done_hands: number;
  cached_hands: number;
  failed_hands: number;
  charged_hands: number;
  error_text: string;
  created_at: number;
  updated_at: number;
}

export interface StudySetPreviewRequest {
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  hand_uids?: number[];
  focus_street?: string | null;
  stat_id?: string | null;
  coach_player_name?: string | null;
  include_already_sent?: boolean;
  max_hands?: number | null;
}

export interface StudySetPreviewResponse {
  subject_label: string;
  hero_player_id: number | null;
  hero_nick: string | null;
  is_cabinet_owner: boolean;
  cabinet_school_auto_upload?: boolean;
  known_cards_pct: number | null;
  recommended_mode: StudySetMode;
  total_input_hands: number;
  eligible_hands: number;
  mistakes_eligible_hands?: number;
  cached_eval_hands: number;
  to_evaluate_hands: number;
  capped_evaluate_hands: number;
  skipped_no_cards: number;
  skipped_non_mtt_or_plo: number;
  skipped_rit: number;
  skipped_no_decision: number;
  evaluate_price_hands: number;
  study_all_cost_hands: number;
  study_all_eta_seconds: number;
  mistakes_new_to_send: number;
  mistakes_already_sent: number;
  mistakes_already_in_cabinet: number;
  mistakes_will_send: number;
  mistakes_warning: string | null;
  study_warning: string | null;
  coach_mode: boolean;
  hands_left: number | null;
  eval_left: number | null;
}

export interface StartStudySetRequest {
  name?: string | null;
  mode: StudySetMode;
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  hand_uids?: number[];
  focus_street?: string | null;
  stat_id?: string | null;
  folder?: string | null;
  coach_player_name?: string | null;
  include_already_sent?: boolean;
  max_hands?: number | null;
}

export interface StartStudySetResponse {
  set: BulochkaStudySetRecord;
  uploads: BulochkaUploadRecord[];
}

export interface ListStudySetsResponse {
  sets: BulochkaStudySetRecord[];
  folders?: string[];
}

export interface StudySetActionFreqDto {
  action: 'fold' | 'check' | 'call' | 'raise' | 'allin' | string;
  mean_pct: number;
  sum_pct: number;
}

export interface StudySetSummaryDto {
  total_hands: number;
  evaluated_hands: number;
  ok_hands: number;
  zone_10_20_hands: number;
  zone_lt10_hands: number;
  failed_hands: number;
  pending_hands: number;
  focus_street: string;
  target_street_decisions: number;
  fallback_all_street_decisions: number;
  decision_samples: number;
  action_frequencies: StudySetActionFreqDto[];
  avg_raise_size_pot_pct: number | null;
  raise_size_samples: number;
  consensus_breakdown: TopicCountDto[];
  model_names: string[];
}

export interface StudySetHandItemDto {
  eval_key?: string | null;
  ord: number;
  hand_uid: number;
  hero_player_id: number;
  status: string;
  error_text: string;
  hero_name: string;
  position: string;
  hole_cards: string[];
  board_cards: string[];
  net_bb: number;
  timestamp_utc: number;
  worst_zone: string;
  primary_topic: string;
  primary_street: string;
  focus_street_matched: boolean;
  focus_dec_index: number;
  focus_hero_action: string;
  focus_models_consensus: string;
  focus_hero_prob: number;
  pot_bb: number;
  reviewed: boolean;
  starred: boolean;
  has_ask?: boolean;
  format?: string | null;
  game_format?: string | null;
  stakes?: string | null;
  eval: BulochkaEvalPayload | null;
}

export interface StudySetDetailResponse {
  set: BulochkaStudySetRecord;
  folder?: string;
  summary: StudySetSummaryDto;
  items: StudySetHandItemDto[];
}

export interface StudyFoldersResponse {
  folders: string[];
}

export interface CloudStudySyncResponse {
  ok: boolean;
  evals_synced: number;
  study_sets_pulled: number;
  study_sets_deleted: number;
  study_sets_pushed: number;
  backfill_queued: number;
}

export interface UpdateStatusDto {
  current_version: string;
  repo: string;
  key_configured: boolean;
  /** `null` until the user has answered whether to check for updates on startup. */
  auto_check_updates: boolean | null;
  status: 'not_configured' | 'idle' | 'up_to_date' | 'update_available' | 'error' | string;
  latest_version: string | null;
  published_at: string | null;
  commit: string | null;
  release_url: string | null;
  notes_ru: string | null;
  notes_en: string | null;
  msi_filename: string | null;
  msi_size_bytes: number | null;
  msi_sha256: string | null;
  downloaded_path: string | null;
  downloaded_verified: boolean;
  last_checked_at: string | null;
  error: string | null;
}

export type PopupCatalogGameFormat = 'cash' | 'mtt' | 'plo' | 'spin' | 'other';
export type PopupCatalogTableSize = 'hu' | '6max' | '8max' | '9max' | 'other';
export type PopupCatalogSort = 'installs' | 'rating' | 'newest';

export interface CatalogPopupItem {
  popup_uid: string;
  title: string;
  description: string;
  game_format: PopupCatalogGameFormat | string;
  table_size: PopupCatalogTableSize | string;
  tags: string[];
  author_name: string;
  version: number;
  pages_count: number;
  stats_count: number;
  custom_stats_count: number;
  page_titles: string[];
  installs_count: number;
  likes_count: number;
  liked_by_me: boolean;
  is_mine: boolean;
  pack_size_bytes: number;
  pack_sha256: string;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface PopupCatalogListResponse {
  ok: boolean;
  total: number;
  returned: number;
  has_more: boolean;
  next_cursor: string | null;
  items: CatalogPopupItem[];
  connected: boolean;
  installed_local_ids: Record<string, number>;
}

export interface PopupCatalogItemResponse {
  ok: boolean;
  item: CatalogPopupItem;
  connected: boolean;
  installed_local_id: number | null;
}

export interface PopupCatalogLikeResponse {
  ok: boolean;
  popup_uid: string;
  liked: boolean;
  likes_count: number;
}

export interface PopupCatalogInstallResponse {
  ok: boolean;
  popup_uid: string;
  popup_id: number;
  popup_name: string;
  updated_existing: boolean;
  custom_stats_imported: number;
  version: number;
  installs_count: number;
}

export interface PopupCatalogDeleteResponse {
  ok: boolean;
  popup_uid: string;
  deleted: boolean;
}

export interface PopupCatalogPublishRequest {
  popup_id: number;
  title: string;
  description: string;
  game_format: PopupCatalogGameFormat;
  table_size: PopupCatalogTableSize;
  tags: string[];
  author_name: string;
}

export interface PopupCatalogUpdateRequest {
  popup_id?: number;
  title: string;
  description: string;
  game_format: PopupCatalogGameFormat;
  table_size: PopupCatalogTableSize;
  tags: string[];
  author_name: string;
}

export interface SpinPhaseSplit {
  hands: number;
  net_chips: number;
  ev_chips: number;
  chips_per_100: number | null;
  ev_chips_per_100: number | null;
  net_bb_per_100: number | null;
  ev_bb_per_100: number | null;
  cev_per_game: number | null;
}

export interface SpinFinancialSummary {
  summaries_matched: number;
  full_results_matched: number;
  itm_count: number;
  win_count: number;
  itm_pct: number | null;
  win_pct: number | null;
  total_buyin_usd: number;
  total_won_usd: number;
  net_profit_usd: number;
  roi_pct: number | null;
}

export interface SpinBuyinRow {
  label: string;
  buyin_cents: number;
  buyin_currency: string;
  currency_symbol: string;
  tournaments: number;
  hands: number;
  cev_per_game: number | null;
  net_chips_per_game: number | null;
  full_results_matched: number;
  roi_pct: number | null;
}

export interface SpinMultiplierRow {
  key: string;
  label: string;
  tournaments: number;
  share_pct: number | null;
  hands: number;
  cev_per_game: number | null;
  net_chips_per_game: number | null;
  full_results_matched: number;
  win_pct: number | null;
  roi_pct: number | null;
}

export interface SpinStackBracketRow {
  table_state: string;
  position: string;
  bracket: string;
  opps: number;
  fold_pct: number | null;
  limp_pct: number | null;
  min_raise_pct: number | null;
  jam_pct: number | null;
  sample_hand_uids: number[];
}

export interface SpinGameRow {
  room: string;
  tournament_id: string;
  tournament_hash: string;
  title: string;
  hands: number;
  first_timestamp_utc: number;
  last_timestamp_utc: number;
  buyin_cents: number;
  currency_symbol: string;
  buyin_usd: number | null;
  multiplier_x100: number | null;
  total_prize_pool_cents: number | null;
  hero_place: number | null;
  hero_prize_cents: number | null;
  hero_prize_usd: number | null;
  net_chips: number;
  ev_chips: number;
  net_bb: number;
  ev_bb: number;
  sample_hand_uids: number[];
}

export interface SpinAnalyticsReport {
  subject_label: string;
  is_pool_mode: boolean;
  eval_ms: number;
  tournaments_count: number;
  total_hands: number;
  hands_per_game_mean: number | null;
  total_net_chips: number;
  total_ev_chips: number;
  total_net_bb: number;
  total_ev_bb: number;
  cev_per_game: number | null;
  net_chips_per_game: number | null;
  ev_diff_per_game: number | null;
  chips_per_100: number | null;
  ev_chips_per_100: number | null;
  cev_std_dev: number | null;
  cev_min: number | null;
  cev_max: number | null;
  five_six_way?: SpinPhaseSplit;
  four_way?: SpinPhaseSplit;
  three_way: SpinPhaseSplit;
  hu: SpinPhaseSplit;
  financial: SpinFinancialSummary;
  by_buyin: SpinBuyinRow[];
  by_multiplier: SpinMultiplierRow[];
  stack_brackets: SpinStackBracketRow[];
  games: SpinGameRow[];
  effective_filter?: FilterSpec;
  saved_run_id?: number | null;
  db_uuid?: string;
  db_snapshot_sig?: string;
}

export interface SpinReportRequest {
  subject: SubjectSpec;
  filter?: FilterSpec | null;
  max_games_listed?: number;
  save?: boolean;
  title?: string;
  folder?: string;
}

export type ExportSourceMode = 'db' | 'cabinet' | 'hand_uids' | 'pot_report';
export type ExportTextFormat = 'original' | 'pokerstars';
export type ExportOutputMode = 'single_txt' | 'zip_by_day' | 'zip_chunks';

export interface ExportHandsFilterRequest {
  source_mode?: ExportSourceMode;
  subject?: SubjectSpec | null;
  filter?: FilterSpec | null;
  hand_uids?: number[] | null;
  pot_report_req?: PotsReportRequest | null;
  pot_drill?: PotBucketDrill | null;
  expected_db_uuid?: string | null;
  expected_db_snapshot_sig?: string | null;
  vychitka_zone?: string | null;
  vychitka_street?: string | null;
  vychitka_topic?: string | null;
  vychitka_hero_nick?: string | null;
  vychitka_only_unreviewed?: boolean;
  vychitka_only_starred?: boolean;
  vychitka_player?: string | null;
  format?: ExportTextFormat;
  output_mode?: ExportOutputMode;
  chunk_size?: number;
  anonymize?: boolean;
}

export interface ExportHandsStartRequest extends ExportHandsFilterRequest {
  output_path: string;
}

export interface ExportHandsPreviewResponse {
  matched: number;
  subject_label: string;
  source_mode: ExportSourceMode;
  has_vychitka_evals: boolean;
  recommended_zip: boolean;
  browser_download_limit: number;
  db_uuid?: string | null;
  db_snapshot_sig?: string | null;
  warning?: string | null;
}

export interface ExportJobStatusDto {
  job_id: string;
  status: 'running' | 'done' | 'cancelled' | 'error';
  phase: string;
  total_matched: number;
  exported: number;
  skipped: number;
  bytes_written: number;
  files_written: number;
  output_path: string;
  elapsed_sec: number;
  hands_per_sec: number;
  error?: string | null;
}

export type ExportModalPreset =
  | { mode: 'db' }
  | {
      mode: 'vychitka';
      scope: 'cabinet' | 'db';
      zone: 'all' | '<10%' | '10-20%';
      street: string;
      topic: string;
      heroNick: string;
      onlyUnreviewed: boolean;
      onlyStarred: boolean;
      playerParam?: string;
    }
  | {
      mode: 'spot';
      label: string;
      handUids?: number[];
      fetchHandUids?: () => Promise<number[]>;
      subject?: SubjectSpec;
      subjectLabel?: string;
    }
  | {
      mode: 'pot_report';
      label: string;
      potReportReq: PotsReportRequest;
      potDrill?: PotBucketDrill | null;
      expectedDbUuid?: string | null;
      subject?: SubjectSpec;
      subjectLabel?: string;
    };
