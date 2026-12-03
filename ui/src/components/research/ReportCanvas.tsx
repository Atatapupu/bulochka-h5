import React, { useMemo, useState } from 'react';
import {
  ArrowLeftRight,
  BarChart3,
  Hash,
  Info,
  Maximize2,
  Minimize2,
  SlidersHorizontal,
  Sparkles,
  TrendingUp,
} from 'lucide-react';
import type { RangeMatrixDto } from '../../api/types';
import { useI18n } from '../../i18n';
import { fmtInt, fmtNum, fmtSigned, fmtSignedBb } from '../../utils/format';
import { RangeMatrix13x13 } from '../RangeMatrix13x13';

/* ============================================================================
 * ReportCanvas — Modular Hand2Note 5 Analytical Dashboard & Report Renderer
 *
 * Supports:
 *   - Free 12-column Bento / Dashboard Grid (`kind: "dashboard"` or any payload
 *     with `blocks` / `tabs`) — e.g. 4×5 table (`span: 5`) side-by-side with
 *     6×9 matrix (`span: 7`), KPI strip, stacked poker action bars, benchmark
 *     bar charts, dual-metric distributions, callout takeaways, and 13×13 grids.
 *   - Upgraded first-class rendering of `spot_map`, `subjects_compare`,
 *     `distribution`, and generic `table` payloads in the exact warm-graphite
 *     + honey-gold + 5-action-color design system of Hand2Note 5.
 *   - 100% mathematical honesty: NO medians, NO fake zeros, explicit `n` on
 *     low-sample cells, 1-click drilldown into real hands from every cell/bar.
 * ============================================================================ */

export interface ResearchCellShape {
  stat_id?: string;
  actions?: number;
  opps?: number;
  value?: number | null;
  display?: string;
  delta?: number | null;
  ev_from_node_bb_total?: number;
  ev_from_node_bb_mean?: number | null;
  net_bb_total?: number;
  net_bb_mean?: number | null;
  below_min_sample?: boolean;
  sample_hand_uids?: number[];
  tone?: ToneKind;
  bar_pct?: number;
  segments?: StackSegmentShape[];
  tooltip?: string;
}

export interface HonestSummaryShape {
  n?: number;
  sum?: number;
  mean?: number | null;
  min?: number | null;
  max?: number | null;
  std_dev?: number | null;
  sigma?: number | null;
}

export type ToneKind = 'gold' | 'good' | 'bad' | 'info' | 'warn' | 'fold' | 'check' | 'call' | 'raise' | 'allin' | 'neutral';

export type HeatKind = 'none' | 'delta' | 'rate' | 'ev' | 'fold' | 'check' | 'call' | 'raise' | 'allin' | 'gold';

export interface StackSegmentShape {
  key?: string;
  label?: string;
  pct: number;
  color?: string;
  tone?: ToneKind;
  sample_hand_uids?: number[];
}

export interface MatrixColGroupShape {
  label: string;
  span: number;
  tone?: ToneKind;
}

export interface MatrixColShape {
  id: string;
  label: string;
  sub?: string;
  format?: 'pct' | 'ev' | 'int' | 'num' | 'text' | 'stack';
  heat?: HeatKind;
  heat_invert?: boolean;
  heat_max?: number;
  group_start?: boolean;
  align?: 'left' | 'right' | 'center';
  width?: string;
}

export interface MatrixRowShape {
  id: string;
  label: string;
  sub?: string;
  badge?: string;
  n?: number | null;
  kind?: 'normal' | 'baseline' | 'total' | 'section';
  sample_hand_uids?: number[];
}

export interface SpotMapPayloadShape {
  subject_label?: string;
  subtitle?: string;
  row_header?: string;
  baseline_row_id?: string;
  col_groups?: MatrixColGroupShape[];
  rows: MatrixRowShape[];
  cols: MatrixColShape[];
  cells: Record<string, ResearchCellShape>;
  row_summaries?: Record<string, HonestSummaryShape>;
  col_summaries?: Record<string, HonestSummaryShape>;
}

export interface SubjectsCompareRowShape {
  stat_id: string;
  label: string;
  min_sample?: number | null;
  by_subject: Record<string, ResearchCellShape>;
  deltas_vs_reference?: Record<string, number | null>;
  summary?: HonestSummaryShape;
}

export interface SubjectsComparePayloadShape {
  reference_subject_id?: string | null;
  subjects: Array<[string, string]>;
  rows: SubjectsCompareRowShape[];
}

export interface KpiItemShape {
  label: string;
  value: string;
  sub?: string;
  tone?: ToneKind;
  segments?: StackSegmentShape[];
  sample_hand_uids?: number[];
}

export interface StackedBarRowShape {
  id?: string;
  label: string;
  sub?: string;
  n?: number | null;
  highlight?: boolean;
  note?: string;
  note_tone?: ToneKind;
  segments: StackSegmentShape[];
  sample_hand_uids?: number[];
}

export interface BarItemShape {
  id?: string;
  label: string;
  sub?: string;
  value: number | null;
  display?: string;
  delta?: number | null;
  n?: number | null;
  tone?: ToneKind;
  color?: string;
  highlight?: boolean;
  sample_hand_uids?: number[];
}

export interface CalloutItemShape {
  label?: string;
  text: string;
  tone?: ToneKind;
}

export interface DashboardBlockShape {
  id?: string;
  type:
    | 'kpi'
    | 'matrix'
    | 'spot_map'
    | 'table'
    | 'stacked_bars'
    | 'bars'
    | 'distribution'
    | 'callout'
    | 'range_13x13'
    | 'subjects_compare';
  title?: string;
  subtitle?: string;
  badge?: string;
  tone?: ToneKind;
  span?: number; // 1..12 columns in the responsive Bento grid (e.g. 5 + 7, 6 + 6, 4 + 4 + 4, 12)
  compact?: boolean;
  // Type-specific fields (flat for ergonomic Python/JSON authoring!)
  items?: unknown[];
  legend?: Array<{ key?: string; label: string; color?: string; tone?: ToneKind }>;
  row_header?: string;
  baseline_row_id?: string;
  col_groups?: MatrixColGroupShape[];
  rows?: unknown[];
  columns?: Array<{ key: string; label: string; format?: string }>;
  cols?: MatrixColShape[];
  cells?: Record<string, ResearchCellShape>;
  row_summaries?: Record<string, HonestSummaryShape>;
  col_summaries?: Record<string, HonestSummaryShape>;
  // bars block options
  metric_label?: string;
  unit?: string;
  baseline_value?: number | null;
  baseline_label?: string;
  max_value?: number | null;
  // callout options
  text?: string;
  // distribution block options
  buckets?: Array<Record<string, unknown>>;
  summary?: Record<string, unknown>;
  // range_13x13 block options
  matrix?: RangeMatrixDto;
  // subjects_compare block options
  reference_subject_id?: string | null;
  subjects?: Array<[string, string]>;
}

export interface DashboardTabShape {
  id: string;
  label: string;
  badge?: string;
  blocks: DashboardBlockShape[];
}

export interface DashboardPayloadShape {
  subtitle?: string;
  meta_tags?: string[];
  blocks?: DashboardBlockShape[];
  tabs?: DashboardTabShape[];
}

export interface ReportCanvasProps {
  kind: string;
  payload: Record<string, unknown>;
  onOpenHands: (label: string, uids: number[]) => void;
  showFractions: boolean;
  showDeltas: boolean;
  compareTransposed: boolean;
  onToggleCompareTransposed: () => void;
}

/* ============================================================================
 * Helpers & Color Semantics (Locked to tokens.css)
 * ============================================================================ */

function toneColor(tone?: ToneKind, fallback = 'var(--accent)'): string {
  switch (tone) {
    case 'gold':
      return 'var(--accent)';
    case 'good':
      return 'var(--hero)';
    case 'bad':
      return 'var(--a-allin)';
    case 'info':
      return 'var(--a-check)';
    case 'warn':
      return 'var(--a-raise)';
    case 'fold':
      return 'var(--a-fold)';
    case 'check':
      return 'var(--a-check)';
    case 'call':
      return 'var(--a-call)';
    case 'raise':
      return 'var(--a-raise)';
    case 'allin':
      return 'var(--a-allin)';
    case 'neutral':
      return 'var(--dim)';
    default:
      return fallback;
  }
}

function heatBarColor(heat?: HeatKind): string {
  switch (heat) {
    case 'fold':
      return 'var(--a-fold)';
    case 'check':
      return 'var(--a-check)';
    case 'call':
      return 'var(--a-call)';
    case 'raise':
      return 'var(--a-raise)';
    case 'allin':
      return 'var(--a-allin)';
    case 'gold':
    case 'rate':
    default:
      return 'var(--accent)';
  }
}

function asFiniteNum(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) ? v : null;
}

export function extractHandUids(obj: unknown): number[] {
  if (!obj || typeof obj !== 'object') return [];
  const rec = obj as Record<string, unknown>;
  const cand = rec.hand_uids ?? rec.sample_hand_uids ?? rec.hands;
  if (Array.isArray(cand)) {
    return cand
      .map((x) =>
        typeof x === 'number'
          ? x
          : typeof x === 'object' && x && 'hand_uid' in x
            ? Number((x as { hand_uid: unknown }).hand_uid)
            : NaN
      )
      .filter((n) => Number.isFinite(n) && n > 0);
  }
  return [];
}

export function isDashboardPayload(
  p: Record<string, unknown>
): p is Record<string, unknown> & DashboardPayloadShape {
  return (
    (Array.isArray(p.blocks) && p.blocks.length > 0) ||
    (Array.isArray(p.tabs) && p.tabs.length > 0)
  );
}

export function isSpotMapPayload(
  p: Record<string, unknown>
): p is Record<string, unknown> & SpotMapPayloadShape {
  return (
    Array.isArray(p.rows) &&
    Array.isArray(p.cols) &&
    Boolean(p.cells) &&
    typeof p.cells === 'object' &&
    !Array.isArray(p.cells)
  );
}

export function isSubjectsComparePayload(
  p: Record<string, unknown>
): p is Record<string, unknown> & SubjectsComparePayloadShape {
  return (
    Array.isArray(p.subjects) &&
    p.subjects.length > 0 &&
    Array.isArray(p.subjects[0]) &&
    Array.isArray(p.rows) &&
    p.rows.length > 0 &&
    typeof (p.rows[0] as Record<string, unknown>)?.by_subject === 'object'
  );
}

function clampSpan(span?: number): number {
  if (typeof span !== 'number' || !Number.isFinite(span)) return 12;
  return Math.max(2, Math.min(12, Math.round(span)));
}

function looksLikeEvCol(col: MatrixColShape, cells: Record<string, ResearchCellShape>, firstRowId?: string): boolean {
  if (col.format === 'ev' || col.heat === 'ev') return true;
  if (col.format && col.format !== 'num') return false;
  const id = String(col.id ?? '').toLowerCase();
  const lbl = String(col.label ?? '').toLowerCase();
  if (id.startsWith('ev_') || id.endsWith('_ev') || lbl.includes('ev ') || lbl.includes('(bb)') || lbl.includes('bb/100')) {
    return true;
  }
  if (firstRowId) {
    const disp = cells[`${firstRowId}::${col.id}`]?.display ?? '';
    if (typeof disp === 'string' && disp.endsWith('bb')) return true;
  }
  return false;
}

function looksLikeIntCol(col: MatrixColShape): boolean {
  if (col.format === 'int') return true;
  const id = String(col.id ?? '').toLowerCase();
  const lbl = String(col.label ?? '').trim().toLowerCase();
  return id === 'n' || id === 'opps' || id === 'count' || id === 'hands' || lbl === 'n' || lbl === 'рук';
}

function looksLikePctCol(col: MatrixColShape, cells: Record<string, ResearchCellShape>, firstRowId?: string): boolean {
  if (col.format === 'pct') return true;
  if (col.format && col.format !== 'num') return false;
  if (String(col.label ?? '').includes('%')) return true;
  if (firstRowId) {
    const disp = cells[`${firstRowId}::${col.id}`]?.display ?? '';
    if (typeof disp === 'string' && disp.endsWith('%')) return true;
  }
  return false;
}

function inferRowKind(row: MatrixRowShape, idx: number, baselineRowId?: string): 'normal' | 'baseline' | 'total' | 'section' {
  if (row.kind) return row.kind;
  if (baselineRowId && row.id === baselineRowId) return 'baseline';
  const idL = String(row.id ?? '').toLowerCase();
  const lbL = String(row.label ?? '').trim().toLowerCase();
  if (idL === 'total' || idL === 'baseline' || idL === 'pool' || (idx === 0 && (lbL.startsWith('всего') || lbL.startsWith('итого') || lbL.startsWith('total')))) {
    return 'baseline';
  }
  return 'normal';
}

function cleanDisplayVal(display?: string, isPct?: boolean): string {
  if (!display) return '--';
  const trimmed = display.trim();
  // Keep crisp numeric look when column header already declares "%"
  if (isPct && trimmed.endsWith('%')) return trimmed.slice(0, -1);
  return trimmed;
}

/**
 * Smooth multi-stop cell gradient driven by signed deviation Δ from baseline.
 * Replaces noisy inline "+3.6 / -1.4" clutter: weak drift stays subtle,
 * extreme outliers saturate smoothly into rich emerald / coral while keeping
 * crisp high-contrast cream typography.
 */
export function deltaHeatStyle(
  delta: number | null | undefined,
  scale = 18,
  invert = false
): React.CSSProperties | undefined {
  if (delta == null || !Number.isFinite(delta) || Math.abs(delta) < 1.5) return undefined;
  const eff = invert ? -delta : delta;
  const effScale = Math.max(8, Math.min(38, scale));
  const norm = Math.min(1, Math.max(0, (Math.abs(delta) - 1.2) / Math.max(effScale - 1.2, 5)));
  const t = Math.pow(norm, 0.72);
  const aTop = 0.08 + t * 0.42; // 0.08 .. 0.50
  const aBot = 0.045 + t * 0.31; // 0.045 .. 0.355
  const rgb = eff > 0 ? '47, 174, 122' : '232, 96, 104';
  return {
    backgroundImage: `linear-gradient(180deg, rgba(${rgb}, ${aTop.toFixed(3)}) 0%, rgba(${rgb}, ${aBot.toFixed(3)}) 100%)`,
  };
}

function evBgStyle(val: number, maxAbsEv = 10): React.CSSProperties | undefined {
  if (!Number.isFinite(val) || Math.abs(val) < 0.08) return undefined;
  const norm = Math.min(1, Math.abs(val) / Math.max(maxAbsEv, 2.5));
  const t = Math.pow(norm, 0.75);
  const aTop = 0.06 + t * 0.24;
  const aBot = 0.03 + t * 0.16;
  const rgb = val > 0 ? '61, 220, 132' : '242, 119, 122';
  return {
    backgroundImage: `linear-gradient(180deg, rgba(${rgb}, ${aTop.toFixed(3)}) 0%, rgba(${rgb}, ${aBot.toFixed(3)}) 100%)`,
  };
}

/* ============================================================================
 * Block 1: KPI Strip
 * ============================================================================ */

const KpiBlockView: React.FC<{
  items: KpiItemShape[];
  onOpenHands: (label: string, uids: number[]) => void;
}> = ({ items, onOpenHands }) => {
  return (
    <div className="rep-kpi-grid">
      {items.map((it, idx) => {
        const uids = it.sample_hand_uids ?? [];
        const clickable = uids.length > 0;
        const accent = it.tone && it.tone !== 'neutral' ? toneColor(it.tone) : undefined;
        return (
          <div
            key={idx}
            className={`rep-kpi-card ${clickable ? 'clickable' : ''}`}
            style={accent ? { borderTopColor: accent } : undefined}
            onClick={() => {
              if (clickable) onOpenHands(it.label, uids);
            }}
          >
            <div className="rep-kpi-label">{it.label}</div>
            <div className="rep-kpi-val" style={accent ? { color: accent } : undefined}>
              {it.value}
            </div>
            {Array.isArray(it.segments) && it.segments.length > 0 ? (
              <div
                className="rep-kpi-stack"
                title={it.segments
                  .map((s) => {
                    const p = typeof s?.pct === 'number' && Number.isFinite(s.pct) ? s.pct : null;
                    return `${s?.label ?? s?.key ?? ''}: ${p != null ? `${p.toFixed(1)}%` : '--'}`;
                  })
                  .join(' · ')}
              >
                {it.segments.map((seg, sIdx) => {
                  const p = typeof seg?.pct === 'number' && Number.isFinite(seg.pct) ? Math.max(0, seg.pct) : 0;
                  return (
                    <div
                      key={sIdx}
                      className="rep-kpi-stack-seg"
                      style={{
                        width: `${p}%`,
                        background: seg?.color || toneColor(seg?.tone, 'var(--accent)'),
                      }}
                    />
                  );
                })}
              </div>
            ) : null}
            {it.sub ? <div className="rep-kpi-sub">{it.sub}</div> : null}
          </div>
        );
      })}
    </div>
  );
};

/* ============================================================================
 * Block 2: Pro Poker Matrix / Spot Map Table (with Column Groups, Smart Heat,
 *          Baseline Row, Micro-Bars, Inline Stacks, Zero Dead Columns)
 * ============================================================================ */

const MatrixBlockView: React.FC<{
  data: SpotMapPayloadShape;
  compact?: boolean;
  showFractions: boolean;
  showDeltas: boolean;
  onOpenHands: (label: string, uids: number[]) => void;
}> = ({ data, compact = false, showFractions, showDeltas, onOpenHands }) => {
  const { tr } = useI18n();

  const hasRowSummaries = useMemo(() => {
    if (!data.row_summaries) return false;
    return Object.values(data.row_summaries).some((s) => s && (s.n ?? 0) > 0 && s.mean != null);
  }, [data.row_summaries]);

  const hasColSummaries = useMemo(() => {
    if (!data.col_summaries) return false;
    return Object.values(data.col_summaries).some((s) => s && (s.n ?? 0) > 0 && s.mean != null);
  }, [data.col_summaries]);

  const hasRowN = useMemo(
    () => data.rows.some((r) => typeof r.n === 'number' && Number.isFinite(r.n)),
    [data.rows]
  );

  // Detect baseline row for automatic delta calculation when cell.delta isn't explicitly given
  const baselineRowId = useMemo(() => {
    if (data.baseline_row_id) return data.baseline_row_id;
    const found = data.rows.find((r, i) => inferRowKind(r, i) === 'baseline');
    return found?.id;
  }, [data.baseline_row_id, data.rows]);

  const firstDataRowId = useMemo(() => {
    const r = data.rows.find((row) => row.kind !== 'section');
    return r?.id;
  }, [data.rows]);

  // Pre-compute column roles & per-column max (for clean rate micro-bars)
  const colMeta = useMemo(() => {
    const groupBoundaries = new Set<number>();
    if (data.col_groups && data.col_groups.length > 0) {
      let acc = 0;
      for (let i = 0; i < data.col_groups.length; i++) {
        if (i > 0) groupBoundaries.add(acc);
        acc += Math.max(1, data.col_groups[i].span);
      }
    }

    return data.cols.map((col, cIdx) => {
      const isEv = looksLikeEvCol(col, data.cells, firstDataRowId);
      const isInt = looksLikeIntCol(col);
      const isPct = !isEv && !isInt && looksLikePctCol(col, data.cells, firstDataRowId);
      const isStack = col.format === 'stack';
      const heat: HeatKind =
        col.heat ??
        (isEv
          ? 'ev'
          : isPct && baselineRowId
            ? 'delta'
            : 'none');

      let maxVal = col.heat_max ?? 0;
      if (maxVal <= 0 && (heat === 'rate' || heat === 'fold' || heat === 'call' || heat === 'raise' || heat === 'check' || heat === 'allin' || heat === 'gold')) {
        for (const row of data.rows) {
          if (row.kind === 'section') continue;
          const v = data.cells[`${row.id}::${col.id}`]?.value;
          if (typeof v === 'number' && Number.isFinite(v) && v > maxVal) maxVal = v;
        }
        if (maxVal <= 0) maxVal = 100;
      }

      // Compute per-column max |delta| and max |ev| for smooth normalized gradients
      let colDeltaScale = 12;
      let colEvScale = 4;
      const baseValForCol = baselineRowId ? data.cells[`${baselineRowId}::${col.id}`]?.value : undefined;
      for (const row of data.rows) {
        if (row.kind === 'section' || row.id === baselineRowId) continue;
        const c = data.cells[`${row.id}::${col.id}`];
        if (!c || c.below_min_sample) continue;
        if (isEv && typeof c.value === 'number' && Number.isFinite(c.value)) {
          colEvScale = Math.max(colEvScale, Math.abs(c.value));
        } else if (heat === 'delta') {
          const d =
            c.delta ??
            (typeof c.value === 'number' && typeof baseValForCol === 'number'
              ? c.value - baseValForCol
              : null);
          if (d != null && Number.isFinite(d)) {
            colDeltaScale = Math.max(colDeltaScale, Math.abs(d));
          }
        }
      }

      const groupStart = Boolean(col.group_start) || groupBoundaries.has(cIdx);
      const headerHasPct = String(col.label ?? '').includes('%');
      return { col, isEv, isInt, isPct, isStack, heat, maxVal, colDeltaScale, colEvScale, groupStart, headerHasPct };
    });
  }, [data.cols, data.col_groups, data.cells, data.rows, firstDataRowId, baselineRowId]);

  const totalColCount = 1 + (hasRowN ? 1 : 0) + colMeta.length + (hasRowSummaries ? 1 : 0);

  return (
    <div className="rep-table-wrap">
      <table className={`rep-table ${compact ? 'compact' : ''}`}>
        <thead>
          {data.col_groups && data.col_groups.length > 0 ? (
            <tr className="rep-group-row">
              <th className="rep-sticky-col" colSpan={hasRowN ? 2 : 1} />
              {data.col_groups.map((grp, gIdx) => (
                <th
                  key={gIdx}
                  colSpan={grp.span}
                  className="rep-group-th"
                  style={{
                    borderTopColor: toneColor(grp.tone, 'var(--line-3)'),
                    borderLeft: '1px solid var(--line-2)',
                  }}
                >
                  <span style={{ color: grp.tone ? toneColor(grp.tone) : 'var(--dim)' }}>
                    {grp.label}
                  </span>
                </th>
              ))}
              {hasRowSummaries ? <th className="rep-group-th" /> : null}
            </tr>
          ) : null}
          <tr>
            <th className="rep-sticky-col">{data.row_header || tr('Спот', 'Spot')}</th>
            {hasRowN ? <th className="num rep-n-col">n</th> : null}
            {colMeta.map(({ col, groupStart }) => (
              <th
                key={col.id}
                className={`${col.align === 'left' ? '' : 'num'} ${groupStart ? 'rep-grp-sep' : ''}`}
                style={col.width ? { width: col.width } : undefined}
              >
                <div>{col.label}</div>
                {col.sub ? <div className="rep-th-sub">{col.sub}</div> : null}
              </th>
            ))}
            {hasRowSummaries ? (
              <th className="num rep-grp-sep">
                {tr('Среднее', 'Mean')} (n · <span className="keep-case">σ</span>)
              </th>
            ) : null}
          </tr>
        </thead>
        <tbody>
          {data.rows.map((row, rIdx) => {
            const rKind = inferRowKind(row, rIdx, baselineRowId);
            if (rKind === 'section') {
              return (
                <tr key={row.id} className="rep-section-row">
                  <td colSpan={totalColCount}>
                    <span className="rep-section-lbl">{row.label}</span>
                    {row.sub ? <span className="rep-section-sub">{row.sub}</span> : null}
                  </td>
                </tr>
              );
            }

            const isBaseline = rKind === 'baseline' || rKind === 'total';
            const rSum = hasRowSummaries ? data.row_summaries?.[row.id] : undefined;
            const rowUids = row.sample_hand_uids ?? [];

            return (
              <tr key={row.id} className={isBaseline ? 'rep-baseline-row' : undefined}>
                <td
                  className={`rep-sticky-col rep-row-lbl-cell ${rowUids.length > 0 ? 'clickable' : ''}`}
                  onClick={() => {
                    if (rowUids.length > 0) onOpenHands(row.label, rowUids);
                  }}
                >
                  <div className="rep-row-lbl-main">
                    <span className="rep-row-name">{row.label}</span>
                    {row.badge ? <span className="rep-row-badge">{row.badge}</span> : null}
                  </div>
                  {row.sub ? <div className="rep-row-sub">{row.sub}</div> : null}
                </td>

                {hasRowN ? (
                  <td className="num rep-n-cell">
                    {row.n != null ? fmtInt(row.n) : '--'}
                  </td>
                ) : null}

                {colMeta.map(({ col, isEv, isInt, isPct, isStack, heat, maxVal, colDeltaScale, colEvScale, groupStart, headerHasPct }) => {
                  const cell = data.cells[`${row.id}::${col.id}`];
                  const uids = cell?.sample_hand_uids ?? [];
                  const clickable = uids.length > 0;
                  const lowSample = Boolean(cell?.below_min_sample);
                  const val = cell?.value;

                  // Compute delta vs baseline row if applicable
                  let delta: number | null = cell?.delta ?? null;
                  if (delta == null && !isBaseline && baselineRowId && typeof val === 'number' && Number.isFinite(val)) {
                    const baseVal = data.cells[`${baselineRowId}::${col.id}`]?.value;
                    if (typeof baseVal === 'number' && Number.isFinite(baseVal)) {
                      delta = val - baseVal;
                    }
                  }

                  // Determine cell background & micro-bar cleanly (zero muddy overlap!)
                  let cellBgStyle: React.CSSProperties | undefined;
                  let microBarPct: number | null = null;
                  let microBarColor = heatBarColor(heat);
                  let valColor: string | undefined = val == null && !cell?.display ? 'var(--faint)' : undefined;

                  if (cell?.tone) {
                    valColor = toneColor(cell.tone);
                  }

                  if (isEv && typeof val === 'number' && Number.isFinite(val)) {
                    valColor = val > 0.005 ? 'var(--hero)' : val < -0.005 ? 'var(--a-allin)' : 'var(--dim)';
                    if (!lowSample) cellBgStyle = evBgStyle(val, colEvScale);
                  } else if (heat === 'delta' && !isBaseline && !lowSample && delta != null) {
                    cellBgStyle = deltaHeatStyle(delta, colDeltaScale, col.heat_invert);
                  } else if (
                    (heat === 'rate' || heat === 'fold' || heat === 'call' || heat === 'raise' || heat === 'check' || heat === 'allin' || heat === 'gold') &&
                    typeof val === 'number' &&
                    Number.isFinite(val) &&
                    val > 0
                  ) {
                    microBarPct = Math.max(4, Math.min(100, cell?.bar_pct ?? (val / Math.max(maxVal, 1)) * 100));
                    if (heat === 'raise') valColor = undefined;
                  }

                  // Decide what sub-sample text to display (never print redundant "17 723/17 723" or "9 / n=9"!)
                  let subText: string | null = null;
                  if (cell && (cell.opps ?? 0) > 0 && !isInt) {
                    const sameActOpp = cell.actions === cell.opps;
                    if (showFractions) {
                      subText = sameActOpp || isEv
                        ? `n ${fmtInt(cell.opps)}`
                        : `${fmtInt(cell.actions)}/${fmtInt(cell.opps)}`;
                    } else if (lowSample) {
                      subText = `n=${fmtInt(cell.opps)}`;
                    }
                  }

                  const tooltipParts: string[] = [];
                  if (cell?.tooltip) {
                    tooltipParts.push(cell.tooltip);
                  } else if (cell) {
                    tooltipParts.push(`${row.label} · ${col.label}: ${cell.display ?? '--'}`);
                    if ((cell.opps ?? 0) > 0) {
                      tooltipParts.push(
                        cell.actions === cell.opps
                          ? `n = ${fmtInt(cell.opps)}`
                          : `${fmtInt(cell.actions)} / ${fmtInt(cell.opps)}`
                      );
                    }
                    if (!isEv && cell.ev_from_node_bb_mean != null && Number.isFinite(cell.ev_from_node_bb_mean)) {
                      tooltipParts.push(`EV ${fmtSignedBb(cell.ev_from_node_bb_mean, 2)}`);
                    }
                    if (delta != null && !isBaseline && isPct) {
                      tooltipParts.push(`Δ ${fmtSigned(delta, 1)} ${tr('п.п.', 'pp')}`);
                    }
                    if (uids.length > 0) {
                      tooltipParts.push(tr(`клик → ${uids.length} раздач`, `click → ${uids.length} hands`));
                    }
                  }

                  const dispText = cleanDisplayVal(cell?.display, isPct && headerHasPct);
                  const showDeltaBadge =
                    showDeltas &&
                    !isBaseline &&
                    !lowSample &&
                    isPct &&
                    delta != null &&
                    Math.abs(delta) >= 1.5;

                  return (
                    <td
                      key={col.id}
                      className={`${col.align === 'left' ? '' : 'num'} rep-cell ${clickable ? 'clickable' : ''} ${lowSample ? 'low-sample' : ''} ${groupStart ? 'rep-grp-sep' : ''}`}
                      style={cellBgStyle}
                      title={tooltipParts.join(' · ') || '--'}
                      onClick={() => {
                        if (clickable) onOpenHands(`${row.label} · ${col.label}`, uids);
                      }}
                    >
                      {isStack && Array.isArray(cell?.segments) && cell.segments.length > 0 ? (
                        <div className="rep-cell-stack">
                          {cell.segments.map((seg, sIdx) => {
                            const sp = typeof seg?.pct === 'number' && Number.isFinite(seg.pct) ? Math.max(0, seg.pct) : 0;
                            const spDisp = typeof seg?.pct === 'number' && Number.isFinite(seg.pct) ? `${seg.pct.toFixed(1)}%` : '--';
                            return (
                              <div
                                key={sIdx}
                                style={{
                                  width: `${sp}%`,
                                  background: seg?.color || toneColor(seg?.tone, 'var(--accent)'),
                                }}
                                title={`${seg?.label ?? seg?.key ?? ''}: ${spDisp}`}
                              />
                            );
                          })}
                        </div>
                      ) : (
                        <>
                          <div className="rep-cell-top">
                            <span
                              className={dispText === '--' ? 'no-data' : 'rep-cell-val'}
                              style={valColor ? { color: valColor } : undefined}
                            >
                              {dispText}
                            </span>
                            {showDeltaBadge && delta != null ? (
                              <span
                                className="rep-cell-delta"
                                style={{
                                  color: (col.heat_invert ? -delta : delta) >= 0 ? 'var(--hero)' : 'var(--a-allin)',
                                }}
                              >
                                {fmtSigned(delta, 1)}
                              </span>
                            ) : null}
                          </div>
                          {subText ? <div className="rep-cell-sub">{subText}</div> : null}
                          {microBarPct != null ? (
                            <div className="rep-micro-bar">
                              <div
                                className="rep-micro-bar-fill"
                                style={{ width: `${microBarPct}%`, background: microBarColor }}
                              />
                            </div>
                          ) : null}
                        </>
                      )}
                    </td>
                  );
                })}

                {hasRowSummaries ? (
                  <td className="num dim rep-grp-sep">
                    {rSum && (rSum.n ?? 0) > 0 ? (
                      <>
                        <b style={{ color: 'var(--text)' }}>{fmtNum(rSum.mean, 1)}</b>{' '}
                        <span style={{ fontSize: 10.5 }}>
                          (n={rSum.n}, σ={fmtNum(rSum.std_dev ?? rSum.sigma, 1)})
                        </span>
                      </>
                    ) : (
                      '--'
                    )}
                  </td>
                ) : null}
              </tr>
            );
          })}

          {hasColSummaries ? (
            <tr className="rep-summary-row">
              <td className="rep-sticky-col" style={{ fontWeight: 700, color: 'var(--accent)' }}>
                {tr('Среднее по строкам', 'Row Mean')}
              </td>
              {hasRowN ? <td className="num faint">--</td> : null}
              {colMeta.map(({ col, groupStart }) => {
                const cSum = data.col_summaries?.[col.id];
                return (
                  <td key={col.id} className={`num ${groupStart ? 'rep-grp-sep' : ''}`}>
                    {cSum && (cSum.n ?? 0) > 0 ? (
                      <>
                        <div className="rep-cell-val">{fmtNum(cSum.mean, 1)}</div>
                        <div className="rep-cell-sub">
                          {fmtNum(cSum.min, 1)}..{fmtNum(cSum.max, 1)} · σ={fmtNum(cSum.std_dev ?? cSum.sigma, 1)}
                        </div>
                      </>
                    ) : (
                      <span className="no-data">--</span>
                    )}
                  </td>
                );
              })}
              {hasRowSummaries ? <td className="num faint rep-grp-sep">--</td> : null}
            </tr>
          ) : null}
        </tbody>
      </table>
    </div>
  );
};

/* ============================================================================
 * Block 3: 100% Poker Stacked Strategy Bars (RFI/Limp/Fold or Fold/Call/Raise)
 * ============================================================================ */

const StackedBarsBlockView: React.FC<{
  legend?: Array<{ key?: string; label: string; color?: string; tone?: ToneKind }>;
  items: StackedBarRowShape[];
  onOpenHands: (label: string, uids: number[]) => void;
}> = ({ legend, items, onOpenHands }) => {
  const { tr } = useI18n();
  return (
    <div className="rep-sbars">
      {legend && legend.length > 0 ? (
        <div className="rep-sbars-legend">
          {legend.map((l, idx) => (
            <span key={idx} className="rep-legend-item">
              <span
                className="rep-legend-dot"
                style={{ background: l.color || toneColor(l.tone, 'var(--accent)') }}
              />
              <span>{l.label}</span>
            </span>
          ))}
        </div>
      ) : null}

      <div className="rep-sbars-list">
        {items.map((row, idx) => {
          const rowUids = row.sample_hand_uids ?? [];
          return (
            <div key={row.id ?? idx} className={`rep-sbar-row ${row.highlight ? 'highlight' : ''}`}>
              <div
                className={`rep-sbar-lbl ${rowUids.length > 0 ? 'clickable' : ''}`}
                title={row.sub ? `${row.label} — ${row.sub}` : row.label}
                onClick={() => {
                  if (rowUids.length > 0) onOpenHands(row.label, rowUids);
                }}
              >
                <span className="rep-sbar-name">{row.label}</span>
                {row.n != null ? <span className="rep-sbar-n">n={fmtInt(row.n)}</span> : null}
              </div>

              <div className="rep-sbar-track">
                {(Array.isArray(row.segments) ? row.segments : []).map((seg, sIdx) => {
                  const segUids = Array.isArray(seg?.sample_hand_uids) ? seg.sample_hand_uids : [];
                  const segColor = seg?.color || toneColor(seg?.tone, 'var(--accent)');
                  const segPctNum = typeof seg?.pct === 'number' && Number.isFinite(seg.pct) ? seg.pct : 0;
                  const showNum = segPctNum >= 12.5;
                  return (
                    <button
                      key={sIdx}
                      type="button"
                      disabled={segUids.length === 0}
                      className={`rep-sbar-seg ${segUids.length > 0 ? 'clickable' : ''}`}
                      style={{
                        width: `${Math.max(0, segPctNum)}%`,
                        background: segColor,
                      }}
                      title={`${row.label} · ${seg?.label ?? seg?.key ?? ''}: ${segPctNum.toFixed(1)}%${
                        segUids.length > 0 ? ` (${tr(`клик → ${segUids.length} раздач`, `click → ${segUids.length} hands`)})` : ''
                      }`}
                      onClick={() => {
                        if (segUids.length > 0) {
                          onOpenHands(`${row.label} · ${seg?.label ?? seg?.key ?? ''}`, segUids);
                        }
                      }}
                    >
                      {showNum ? <span>{segPctNum.toFixed(0)}%</span> : null}
                    </button>
                  );
                })}
              </div>

              {row.note ? (
                <span
                  className="rep-sbar-note num"
                  style={row.note_tone ? { color: toneColor(row.note_tone) } : undefined}
                >
                  {row.note}
                </span>
              ) : null}
            </div>
          );
        })}
      </div>
    </div>
  );
};

/* ============================================================================
 * Block 4: Horizontal Benchmark Bars (with optional vertical baseline line!)
 * ============================================================================ */

const BarsBlockView: React.FC<{
  items: BarItemShape[];
  unit?: string;
  baselineValue?: number | null;
  baselineLabel?: string;
  maxValue?: number | null;
  showDeltas?: boolean;
  onOpenHands: (label: string, uids: number[]) => void;
}> = ({ items, unit = '%', baselineValue, baselineLabel, maxValue, showDeltas = false, onOpenHands }) => {
  const maxV = useMemo(() => {
    if (typeof maxValue === 'number' && maxValue > 0) return maxValue;
    let mx = typeof baselineValue === 'number' ? Math.abs(baselineValue) : 0;
    for (const it of items) {
      if (it.value != null && Math.abs(it.value) > mx) mx = Math.abs(it.value);
    }
    return mx > 0 ? mx * 1.12 : 100;
  }, [items, baselineValue, maxValue]);

  const basePct =
    typeof baselineValue === 'number' && Number.isFinite(baselineValue) && maxV > 0
      ? Math.max(0, Math.min(100, (baselineValue / maxV) * 100))
      : null;

  return (
    <div className="rep-bars">
      {basePct != null && baselineLabel ? (
        <div className="rep-bars-legend">
          <span className="rep-bars-base-tag">
            <span className="rep-bars-base-line-ic" />
            {baselineLabel}
          </span>
        </div>
      ) : null}
      <div className="rep-bars-list">
        {items.map((it, idx) => {
          const uids = it.sample_hand_uids ?? [];
          const clickable = uids.length > 0;
          const pct =
            it.value != null && Number.isFinite(it.value) && maxV > 0
              ? Math.max(2, Math.min(100, (Math.max(0, it.value) / maxV) * 100))
              : 0;
          const fillColor = it.color || toneColor(it.tone, 'var(--accent)');
          const disp =
            it.display ??
            (typeof it.value === 'number' && Number.isFinite(it.value) ? `${it.value.toFixed(1)}${unit}` : '--');
          return (
            <div
              key={it.id ?? idx}
              className={`rep-bar-row ${clickable ? 'clickable' : ''} ${it.highlight ? 'highlight' : ''}`}
              onClick={() => {
                if (clickable) onOpenHands(it.label, uids);
              }}
            >
              <div className="rep-bar-lbl">
                <span className="rep-bar-name">{it.label}</span>
                {it.n != null ? <span className="rep-bar-n">n={fmtInt(it.n)}</span> : null}
              </div>
              <div className="rep-bar-track">
                {pct > 0 ? (
                  <div className="rep-bar-fill" style={{ width: `${pct}%`, background: fillColor }} />
                ) : null}
                {basePct != null ? (
                  <div className="rep-bar-baseline" style={{ left: `${basePct}%` }} />
                ) : null}
              </div>
              <div className="rep-bar-val num">
                <span>{disp}</span>
                {showDeltas && it.delta != null && Number.isFinite(it.delta) ? (
                  <span
                    className="rep-cell-delta"
                    style={{ color: it.delta >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                  >
                    {fmtSigned(it.delta, 1)}
                  </span>
                ) : null}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
};

/* ============================================================================
 * Block 5: Callout / Analytical Takeaways Card
 * ============================================================================ */

const CalloutBlockView: React.FC<{
  tone?: ToneKind;
  text?: string;
  items?: CalloutItemShape[];
}> = ({ tone = 'gold', text, items }) => {
  const accent = toneColor(tone, 'var(--accent)');
  return (
    <div className="rep-callout" style={{ borderLeftColor: accent }}>
      {text ? <div className="rep-callout-text">{text}</div> : null}
      {items && items.length > 0 ? (
        <ul className="rep-callout-list">
          {items.map((it, idx) => (
            <li key={idx}>
              {it.label ? (
                <b style={it.tone ? { color: toneColor(it.tone) } : undefined}>{it.label}: </b>
              ) : null}
              <span>{it.text}</span>
            </li>
          ))}
        </ul>
      ) : null}
    </div>
  );
};

/* ============================================================================
 * Block 6: Subjects Compare Matrix (Upgraded Visual Hierarchy + Transpose)
 * ============================================================================ */

const SubjectsCompareBlockView: React.FC<{
  data: SubjectsComparePayloadShape;
  showFractions: boolean;
  showDeltas: boolean;
  transposed: boolean;
  onToggleTransposed: () => void;
  onOpenHands: (label: string, uids: number[]) => void;
  hideInternalToolbar?: boolean;
}> = ({
  data,
  showFractions,
  showDeltas,
  transposed,
  onToggleTransposed,
  onOpenHands,
  hideInternalToolbar = false,
}) => {
  const { tr } = useI18n();
  const rowScaleMap = useMemo(() => {
    const m = new Map<string, number>();
    for (const row of data.rows) {
      let mx = 10;
      if (row.deltas_vs_reference) {
        for (const [sid, d] of Object.entries(row.deltas_vs_reference)) {
          if (sid === data.reference_subject_id) continue;
          if (d != null && Number.isFinite(d)) mx = Math.max(mx, Math.abs(d));
        }
      }
      m.set(row.stat_id, mx);
    }
    return m;
  }, [data.rows, data.reference_subject_id]);
  return (
    <div style={{ display: 'grid', gap: 8 }}>
      {!hideInternalToolbar ? (
        <div className="rep-subbar">
          <span className="dim" style={{ fontSize: 12 }}>
            {tr('Клик по ячейке открывает привязанные раздачи', 'Click any cell to open linked hands')}
          </span>
          <button
            type="button"
            className={`pd-btn xs ${transposed ? 'active' : ''}`}
            aria-pressed={transposed}
            onClick={onToggleTransposed}
          >
            <ArrowLeftRight size={12} />
            {transposed
              ? tr('Субъекты ↓ · Статы →', 'Subjects ↓ · Stats →')
              : tr('Статы ↓ · Субъекты →', 'Stats ↓ · Subjects →')}
          </button>
        </div>
      ) : null}
      <div className="rep-card">
        <div className="rep-table-wrap">
          {!transposed ? (
            <table className="rep-table cmp-table">
              <thead>
                <tr>
                  <th className="rep-sticky-col">{tr('Стат', 'Stat')}</th>
                  {data.subjects.map(([sid, slabel]) => (
                    <th key={sid} className="num">
                      {slabel}
                      {data.reference_subject_id === sid ? (
                        <span className="pd-badge gold" style={{ marginLeft: 5, fontSize: 9.5 }}>
                          {tr('Эталон', 'Ref')}
                        </span>
                      ) : null}
                    </th>
                  ))}
                  <th className="num rep-grp-sep">
                    {tr('Ср.', 'Mean')} / <span className="keep-case">σ</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {data.rows.map((row) => (
                  <tr key={row.stat_id}>
                    <td className="rep-sticky-col rep-row-lbl-cell" title={row.stat_id}>
                      <span className="rep-row-name">{row.label}</span>
                    </td>
                    {data.subjects.map(([sid, slabel]) => {
                      const cell = row.by_subject?.[sid];
                      const delta = row.deltas_vs_reference?.[sid];
                      const uids = cell?.sample_hand_uids ?? [];
                      const isRef = data.reference_subject_id === sid;
                      const lowSample = Boolean(cell?.below_min_sample);
                      const bg = !isRef && !lowSample && delta != null ? deltaHeatStyle(delta, rowScaleMap.get(row.stat_id) ?? 16) : undefined;
                      const disp = cell?.display?.endsWith('%')
                        ? cell.display.slice(0, -1)
                        : (cell?.display ?? '--');
                      return (
                        <td
                          key={sid}
                          className={`num rep-cell ${uids.length > 0 ? 'clickable' : ''} ${lowSample ? 'low-sample' : ''}`}
                          style={bg}
                          title={`${row.label} · ${slabel}: ${cell?.display ?? '--'}${
                            !isRef && delta != null ? ` (Δ ${fmtSigned(delta, 1)})` : ''
                          }${
                            cell && (cell.opps ?? 0) > 0 ? ` · ${fmtInt(cell.actions)}/${fmtInt(cell.opps)}` : ''
                          }`}
                          onClick={() => {
                            if (uids.length > 0) onOpenHands(`${row.label} · ${slabel}`, uids);
                          }}
                        >
                          <div className="rep-cell-top">
                            <span className={cell?.value == null ? 'no-data' : 'rep-cell-val'}>
                              {disp}
                            </span>
                            {showDeltas && !isRef && delta != null ? (
                              <span
                                className="rep-cell-delta"
                                style={{ color: delta >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                              >
                                {fmtSigned(delta, 1)}
                              </span>
                            ) : null}
                          </div>
                          {showFractions && cell && (cell.opps ?? 0) > 0 ? (
                            <div className="rep-cell-sub">{fmtInt(cell.opps)}</div>
                          ) : null}
                        </td>
                      );
                    })}
                    <td className="num dim rep-grp-sep">
                      {row.summary?.mean != null ? (
                        <>
                          <div className="rep-cell-val">{fmtNum(row.summary.mean, 1)}</div>
                          <div className="rep-cell-sub">
                            σ={fmtNum(row.summary.std_dev ?? row.summary.sigma, 1)}
                          </div>
                        </>
                      ) : (
                        '--'
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            <table className="rep-table cmp-table">
              <thead>
                <tr>
                  <th className="rep-sticky-col">{tr('Субъект', 'Subject')}</th>
                  {data.rows.map((row) => (
                    <th key={row.stat_id} className="num" title={row.stat_id}>
                      {row.label}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {data.subjects.map(([sid, slabel]) => {
                  const isRef = data.reference_subject_id === sid;
                  return (
                    <tr key={sid} className={isRef ? 'rep-baseline-row' : undefined}>
                      <td className="rep-sticky-col rep-row-lbl-cell">
                        <div className="rep-row-lbl-main">
                          <span className="rep-row-name">{slabel}</span>
                          {isRef ? (
                            <span className="pd-badge gold" style={{ fontSize: 9.5 }}>
                              {tr('Эталон', 'Ref')}
                            </span>
                          ) : null}
                        </div>
                      </td>
                      {data.rows.map((row) => {
                        const cell = row.by_subject?.[sid];
                        const delta = row.deltas_vs_reference?.[sid];
                        const uids = cell?.sample_hand_uids ?? [];
                        const lowSample = Boolean(cell?.below_min_sample);
                        const bg = !isRef && !lowSample && delta != null ? deltaHeatStyle(delta, rowScaleMap.get(row.stat_id) ?? 16) : undefined;
                        const disp = cell?.display?.endsWith('%')
                          ? cell.display.slice(0, -1)
                          : (cell?.display ?? '--');
                        return (
                          <td
                            key={row.stat_id}
                            className={`num rep-cell ${uids.length > 0 ? 'clickable' : ''} ${lowSample ? 'low-sample' : ''}`}
                            style={bg}
                            title={`${slabel} · ${row.label}: ${cell?.display ?? '--'}${
                              !isRef && delta != null ? ` (Δ ${fmtSigned(delta, 1)})` : ''
                            }${
                              cell && (cell.opps ?? 0) > 0 ? ` · ${fmtInt(cell.actions)}/${fmtInt(cell.opps)}` : ''
                            }`}
                            onClick={() => {
                              if (uids.length > 0) onOpenHands(`${slabel} · ${row.label}`, uids);
                            }}
                          >
                            <div className="rep-cell-top">
                              <span className={cell?.value == null ? 'no-data' : 'rep-cell-val'}>
                                {disp}
                              </span>
                              {showDeltas && !isRef && delta != null ? (
                                <span
                                  className="rep-cell-delta"
                                  style={{ color: delta >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                                >
                                  {fmtSigned(delta, 1)}
                                </span>
                              ) : null}
                            </div>
                            {showFractions && cell && (cell.opps ?? 0) > 0 ? (
                              <div className="rep-cell-sub">{fmtInt(cell.opps)}</div>
                            ) : null}
                          </td>
                        );
                      })}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          )}
        </div>
      </div>
    </div>
  );
};

/* ============================================================================
 * Block 7: Distribution & Generic Table Renderer (shared for standalone & block)
 * ============================================================================ */

const UID_ONLY_TABLE_KEYS = new Set([
  'hand_uids',
  'sample_hand_uids',
]);

const IGNORED_TABLE_KEYS = new Set([
  'hand_uids',
  'hands',
  'sample_hand_uids',
  'bucket_index',
  'lo_bp',
  'hi_bp',
]);

const SECONDARY_TABLE_KEYS = new Set([
  'ev_from_node_bb_sum',
  'ev_from_node_bb_min',
  'ev_from_node_bb_max',
  'ev_from_node_bb_sigma',
  'net_bb_sum',
]);

const SIGNED_COLOR_KEYS = new Set([
  'ev_from_node_bb_mean',
  'ev_from_node_bb_sum',
  'ev_bb_mean',
  'net_bb_mean',
  'net_bb_sum',
  'bb_100',
  'ev_bb_100',
  'nsd_bb_100',
  'net_bb',
  'ev_bb',
]);

const COLUMN_PRIORITY = [
  'label',
  'spot',
  'name',
  'subject',
  'count',
  'hands',
  'share_display',
  'share_pct',
  'mean_size_pct',
  'ev_from_node_bb_mean',
  'net_bb_mean',
  'ev_from_node_bb_sum',
  'ev_from_node_bb_min',
  'ev_from_node_bb_max',
  'ev_from_node_bb_sigma',
  'net_bb_sum',
];

function fmtHandsBtnLabel(n: number, lang: 'ru' | 'en'): string {
  const count = fmtInt(n);
  if (lang === 'en') return `${count} ${n === 1 ? 'hand' : 'hands'} →`;
  const mod100 = n % 100;
  const mod10 = n % 10;
  const noun =
    mod100 >= 11 && mod100 <= 14 ? 'раздач' : mod10 === 1 ? 'раздача' : mod10 >= 2 && mod10 <= 4 ? 'раздачи' : 'раздач';
  return `${count} ${noun} →`;
}

function prettyColLabel(key: string, lang: 'ru' | 'en'): React.ReactNode {
  const en = lang === 'en';
  switch (key) {
    case 'label':
      return en ? 'Bucket' : 'Интервал';
    case 'group':
      return en ? 'Group' : 'Группа';
    case 'spot':
      return en ? 'Spot' : 'Спот';
    case 'name':
      return en ? 'Name' : 'Название';
    case 'subject':
      return en ? 'Subject' : 'Субъект';
    case 'count':
      return 'n';
    case 'hands':
      return en ? 'Hands' : 'Руки';
    case 'pos':
      return en ? 'Pos' : 'Поз.';
    case 'cards':
      return en ? 'Cards' : 'Рука';
    case 'board':
      return en ? 'Board' : 'Борд';
    case 'net_money':
      return 'Net $';
    case 'bb_100':
      return 'bb/100';
    case 'ev_bb_100':
      return 'EV bb/100';
    case 'nsd_bb_100':
      return 'Non-SD bb/100';
    case 'mean_pot':
      return en ? 'Avg Pot' : 'Ср. банк';
    case 'mean_inv':
      return en ? 'Avg Inv' : 'Ср. влож.';
    case 'win_pct':
      return 'Win %';
    case 'pot_bb':
      return en ? 'Pot bb' : 'Банк bb';
    case 'net_bb':
      return 'Net bb';
    case 'ev_bb':
      return 'EV bb';
    case 'inv_bb':
      return en ? 'Inv bb' : 'Влож. bb';
    case 'stack_bb':
      return en ? 'Stack bb' : 'Стек bb';
    case 'share_display':
    case 'share_pct':
      return en ? 'Share' : 'Доля';
    case 'mean_size_pct':
      return en ? 'Avg Size' : 'Ср. сайз';
    case 'ev_from_node_bb_mean':
      return en ? 'Node EV' : 'EV решения';
    case 'ev_from_node_bb_sum':
      return en ? 'EV Sum' : 'Сумма EV';
    case 'ev_from_node_bb_min':
      return en ? 'Min (bb)' : 'Мин (bb)';
    case 'ev_from_node_bb_max':
      return en ? 'Max (bb)' : 'Макс (bb)';
    case 'ev_from_node_bb_sigma':
      return (
        <>
          <span className="keep-case">σ</span> (bb)
        </>
      );
    case 'ev_display':
      return 'EV (bb)';
    case 'net_bb_mean':
      return en ? 'Net Mean' : 'Итог ср.';
    case 'net_bb_sum':
      return en ? 'Net Sum' : 'Итог сумма';
    default:
      return key;
  }
}

function renderGenericCell(colKey: string, val: unknown, lang: 'ru' | 'en' = 'ru', colFormat?: string): string {
  if (val === null || val === undefined) return '--';
  if (typeof val === 'number') {
    if (!Number.isFinite(val)) return '--';
    if (colFormat === 'signed_bb' || colKey === 'ev_from_node_bb_mean' || colKey === 'ev_bb_mean' || colKey === 'net_bb_mean' || colKey === 'net_bb' || colKey === 'ev_bb') {
      const decimals = colKey === 'net_bb' || colKey === 'ev_bb' ? 1 : 2;
      return fmtSignedBb(val, decimals);
    }
    if (colFormat === 'signed') {
      return fmtSigned(val, 1);
    }
    if (
      colKey === 'ev_from_node_bb_sum' ||
      colKey === 'net_bb_sum' ||
      colKey === 'ev_from_node_bb_min' ||
      colKey === 'ev_from_node_bb_max'
    ) {
      return fmtSigned(val, 1);
    }
    if (colFormat === 'pct' || colKey === 'mean_size_pct' || colKey === 'share_pct' || colKey === 'win_pct') {
      return `${val.toFixed(1)}%`;
    }
    if (colFormat === 'bb') {
      return fmtNum(val, 1);
    }
    if (colFormat === 'int') {
      return fmtInt(Math.round(val));
    }
    return Number.isInteger(val) ? fmtInt(val) : fmtNum(val, 2);
  }
  if (typeof val === 'boolean') return val ? (lang === 'en' ? 'Yes' : 'Да') : lang === 'en' ? 'No' : 'Нет';
  if (typeof val === 'string') return val;
  if (Array.isArray(val)) return `[${val.length}]`;
  if (typeof val === 'object') {
    const r = val as Record<string, unknown>;
    if (typeof r.display === 'string') return r.display;
    if (typeof r.pct === 'number' && Number.isFinite(r.pct)) return `${r.pct.toFixed(1)}%`;
    if (typeof r.mean === 'number' && Number.isFinite(r.mean)) return fmtNum(r.mean, 2);
    if (typeof r.value === 'number' && Number.isFinite(r.value)) return fmtNum(r.value, 2);
    return JSON.stringify(val);
  }
  return String(val);
}

const DistributionBlockView: React.FC<{
  rows: Array<Record<string, unknown>>;
  payload: Record<string, unknown>;
  isDistribution: boolean;
  embedded?: boolean;
  onOpenHands: (label: string, uids: number[]) => void;
}> = ({ rows, payload, isDistribution, embedded = false, onOpenHands }) => {
  const { lang, tr } = useI18n();
  const [showDetailedCols, setShowDetailedCols] = useState(false);

  const { allCols, hasSecondaryCols } = useMemo(() => {
    const rawDeclaredCols = (payload as { columns?: unknown }).columns;
    if (Array.isArray(rawDeclaredCols) && rawDeclaredCols.length > 0) {
      const cols: Array<{ key: string; label: React.ReactNode; format?: string }> = [];
      for (const item of rawDeclaredCols) {
        if (!item || typeof item !== 'object') continue;
        const c = item as { key?: unknown; label?: unknown; format?: unknown };
        if (typeof c.key !== 'string' || !c.key) continue;
        if (UID_ONLY_TABLE_KEYS.has(c.key)) continue;
        if (rows.some((r) => Array.isArray(r?.[c.key as string]))) continue;
        const knownLabel = prettyColLabel(c.key, lang);
        const label =
          lang === 'en' && knownLabel !== c.key
            ? knownLabel
            : typeof c.label === 'string' && c.label.trim()
              ? c.label
              : knownLabel;
        cols.push({
          key: c.key,
          label,
          format: typeof c.format === 'string' ? c.format : undefined,
        });
      }
      if (cols.length > 0) {
        return {
          allCols: cols,
          hasSecondaryCols: cols.some((c) => SECONDARY_TABLE_KEYS.has(c.key)),
        };
      }
    }

    const sampleKeys = new Set<string>();
    for (const r of rows) {
      if (!r || typeof r !== 'object') continue;
      for (const k of Object.keys(r)) {
        if (!IGNORED_TABLE_KEYS.has(k)) sampleKeys.add(k);
      }
    }
    const hasShareDisplay = sampleKeys.has('share_display');
    const hasEvMean = sampleKeys.has('ev_from_node_bb_mean');
    const keys = Array.from(sampleKeys)
      .filter((k) => !(hasShareDisplay && k === 'share_pct'))
      .filter((k) => !(hasEvMean && k === 'ev_display'))
      .sort((a, b) => {
        const ia = COLUMN_PRIORITY.indexOf(a);
        const ib = COLUMN_PRIORITY.indexOf(b);
        if (ia !== -1 && ib !== -1) return ia - ib;
        if (ia !== -1) return -1;
        if (ib !== -1) return 1;
        return a.localeCompare(b);
      });
    const cols: Array<{ key: string; label: React.ReactNode; format?: string }> = keys.map((k) => ({
      key: k,
      label: prettyColLabel(k, lang),
    }));
    return {
      allCols: cols,
      hasSecondaryCols: cols.some((c) => SECONDARY_TABLE_KEYS.has(c.key)),
    };
  }, [payload, rows, lang]);

  const visibleCols = useMemo(
    () => (showDetailedCols || !hasSecondaryCols ? allCols : allCols.filter((c) => !SECONDARY_TABLE_KEYS.has(c.key))),
    [allCols, hasSecondaryCols, showDetailedCols]
  );

  const distChartMetrics = useMemo(() => {
    if (!isDistribution) return null;
    const totalCount = rows.reduce(
      (acc, r) => acc + Math.max(0, asFiniteNum(r.count ?? r.n ?? r.actions) ?? 0),
      0
    );
    let maxShare = 1;
    let maxAbsEv = 0.01;
    let hasNegEv = false;
    const items = rows.map((r, idx) => {
      const count = Math.max(0, asFiniteNum(r.count ?? r.n ?? r.actions) ?? 0);
      const sharePct = asFiniteNum(r.share_pct) ?? (totalCount > 0 ? (100 * count) / totalCount : 0);
      const evMean = asFiniteNum(r.ev_from_node_bb_mean ?? r.ev_bb_mean);
      if (sharePct > maxShare) maxShare = sharePct;
      if (evMean != null) {
        if (Math.abs(evMean) > maxAbsEv) maxAbsEv = Math.abs(evMean);
        if (evMean < 0) hasNegEv = true;
      }
      return {
        key: idx,
        label: String(r.label ?? r.bucket ?? r.spot ?? `#${idx + 1}`),
        count,
        sharePct,
        evMean,
        uids: extractHandUids(r),
      };
    });
    return { items, maxShare, maxAbsEv, hasNegEv };
  }, [rows, isDistribution]);

  // Event-weighted KPI summary for standalone distribution
  const kpiItems = useMemo<KpiItemShape[]>(() => {
    if (embedded) return [];
    const s =
      payload.summary && typeof payload.summary === 'object'
        ? (payload.summary as Record<string, unknown>)
        : null;
    let totalEvents = 0;
    let evSum = 0;
    let evN = 0;
    let szSum = 0;
    let szN = 0;
    let best: { label: string; ev: number; count: number } | null = null;
    for (const r of rows) {
      const n = asFiniteNum(r.count ?? r.n ?? r.actions) ?? 0;
      if (n <= 0) continue;
      totalEvents += n;
      const evRow = asFiniteNum(r.ev_from_node_bb_mean ?? r.ev_bb_mean);
      const evRowSum = asFiniteNum(r.ev_from_node_bb_sum);
      if (evRowSum != null) {
        evSum += evRowSum;
        evN += n;
      } else if (evRow != null) {
        evSum += evRow * n;
        evN += n;
      }
      const sz = asFiniteNum(r.mean_size_pct);
      if (sz != null) {
        szSum += sz * n;
        szN += n;
      }
      if (evRow != null && n >= 15 && (!best || evRow > best.ev)) {
        best = { label: String(r.label ?? r.bucket ?? r.spot ?? ''), ev: evRow, count: n };
      }
    }
    const tot = asFiniteNum(s?.total_events) ?? totalEvents;
    if (tot <= 0 && !s) return [];
    const out: KpiItemShape[] = [
      {
        label: tr('Событий (n)', 'Events (n)'),
        value: fmtInt(tot),
        sub:
          asFiniteNum(s?.hands_scanned ?? payload.hands_scanned) != null
            ? `${tr('Скан:', 'Scanned:')} ${fmtInt(asFiniteNum(s?.hands_scanned ?? payload.hands_scanned))}`
            : tr('Всего наблюдений', 'Total observations'),
      },
    ];
    const wEv = asFiniteNum(s?.weighted_ev_from_node_bb) ?? (evN > 0 ? evSum / evN : null);
    if (wEv != null) {
      out.push({
        label: tr('Взвеш. EV решения', 'Weighted Node EV'),
        value: fmtSignedBb(wEv, 2),
        tone: wEv >= 0 ? 'good' : 'bad',
        sub: `${tr('Сумма:', 'Sum:')} ${fmtSigned(asFiniteNum(s?.ev_from_node_bb_sum) ?? evSum, 0)} bb`,
      });
    }
    const wSz = asFiniteNum(s?.weighted_mean_size_pct) ?? (szN > 0 ? szSum / szN : null);
    if (wSz != null) {
      out.push({
        label: tr('Средний сайзинг', 'Avg Sizing'),
        value: `${wSz.toFixed(1)}%`,
        tone: 'gold',
        sub: tr('Взвеш. по частоте', 'Event-weighted'),
      });
    }
    const bLbl = typeof s?.best_bucket_label === 'string' ? s.best_bucket_label : best?.label;
    const bEv = asFiniteNum(s?.best_bucket_ev_bb) ?? best?.ev;
    if (bLbl && bEv != null) {
      out.push({
        label: tr('Лучший интервал', 'Best Bucket'),
        value: bLbl,
        tone: 'gold',
        sub: `${fmtSignedBb(bEv, 2)} · n=${fmtInt(asFiniteNum(s?.best_bucket_n) ?? best?.count ?? 0)}`,
      });
    }
    return out;
  }, [embedded, payload, rows, tr]);

  return (
    <div style={{ display: 'grid', gap: 10 }}>
      {kpiItems.length > 0 ? <KpiBlockView items={kpiItems} onOpenHands={onOpenHands} /> : null}

      {distChartMetrics ? (
        <div className="res-chart-card">
          <div className="res-chart-head">
            <span>{tr('Интервал', 'Bucket')}</span>
            <span className="num">n</span>
            <span>{tr('Доля выборки', 'Sample Share')}</span>
            <span>{tr('EV от решения (bb)', 'Node EV (bb)')}</span>
            <span className="num">{tr('Раздачи', 'Hands')}</span>
          </div>
          {distChartMetrics.items.map((item) => {
            const shareBarW =
              item.count > 0 ? Math.max(3, Math.min(100, (item.sharePct / distChartMetrics.maxShare) * 100)) : 0;
            const evRatio = item.evMean != null ? Math.min(1, Math.abs(item.evMean) / distChartMetrics.maxAbsEv) : 0;
            const evBarPct = distChartMetrics.hasNegEv ? Math.max(2, evRatio * 48) : Math.max(3, evRatio * 96);
            return (
              <div
                key={item.key}
                className={`res-chart-row ${item.uids.length > 0 ? 'clickable' : ''}`}
                onClick={() => {
                  if (item.uids.length > 0) onOpenHands(item.label, item.uids);
                }}
              >
                <span style={{ fontWeight: 650, color: item.count > 0 ? 'var(--text)' : 'var(--faint)' }}>
                  {item.label}
                </span>
                <span className="num dim">{fmtInt(item.count)}</span>
                <div className="res-share-cell">
                  <div className="res-share-track">
                    {shareBarW > 0 ? <div className="res-share-fill" style={{ width: `${shareBarW}%` }} /> : null}
                  </div>
                  <span className="num" style={{ fontSize: 12, color: item.count > 0 ? 'var(--text)' : 'var(--faint)' }}>
                    {item.count > 0 ? `${item.sharePct.toFixed(1)}%` : '--'}
                  </span>
                </div>
                <div className="res-ev-cell">
                  <div className="res-ev-zero-track">
                    {distChartMetrics.hasNegEv ? <span className="res-ev-zero-axis" /> : null}
                    {item.evMean != null ? (
                      <span
                        className={`res-ev-bar ${
                          distChartMetrics.hasNegEv ? (item.evMean >= 0 ? 'pos' : 'neg') : 'only-pos'
                        }`}
                        style={{ width: `${evBarPct}%` }}
                      />
                    ) : null}
                  </div>
                  <span
                    className="num"
                    style={{
                      fontWeight: 700,
                      fontSize: 12.5,
                      color:
                        item.evMean == null ? 'var(--faint)' : item.evMean >= 0 ? 'var(--hero)' : 'var(--a-allin)',
                    }}
                  >
                    {item.evMean != null ? fmtSignedBb(item.evMean, 2) : '--'}
                  </span>
                </div>
                <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                  {item.uids.length > 0 ? (
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={(e) => {
                        e.stopPropagation();
                        onOpenHands(item.label, item.uids);
                      }}
                    >
                      {fmtHandsBtnLabel(item.uids.length, lang)}
                    </button>
                  ) : (
                    <span className="no-data">--</span>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      ) : null}

      {!embedded || !isDistribution ? (
        <>
          {hasSecondaryCols ? (
            <div className="rep-subbar">
              <span className="dim" style={{ fontSize: 12 }}>
                {tr('Клик по строке открывает список раздач', 'Click any row to browse hands')}
              </span>
              <button
                type="button"
                className={`pd-btn xs ${showDetailedCols ? 'active' : 'ghost'}`}
                aria-pressed={showDetailedCols}
                onClick={() => setShowDetailedCols((v) => !v)}
              >
                <SlidersHorizontal size={12} />
                {showDetailedCols
                  ? tr('Скрыть разброс', 'Hide spread')
                  : tr('Подробно (мин/макс/σ)', 'Details (min/max/σ)')}
              </button>
            </div>
          ) : null}
          <div className={embedded ? '' : 'rep-card'}>
            <div className="rep-table-wrap">
              <table className="rep-table">
                <thead>
                  <tr>
                    {visibleCols.map((col, idx) => (
                      <th key={col.key} className={idx > 0 ? 'num' : 'rep-sticky-col'}>
                        {col.label}
                      </th>
                    ))}
                    <th className="num">{tr('Раздачи', 'Hands')}</th>
                  </tr>
                </thead>
                <tbody>
                  {rows.map((row, rIdx) => {
                    const uids = extractHandUids(row);
                    const label = String(row.spot ?? row.label ?? row.subject ?? row.name ?? `#${rIdx + 1}`);
                    return (
                      <tr
                        key={rIdx}
                        className={uids.length > 0 ? 'clickable' : undefined}
                        onClick={() => {
                          if (uids.length > 0) onOpenHands(label, uids);
                        }}
                      >
                        {visibleCols.map((col, cIdx) => {
                          const v = row[col.key];
                          const isFirst = cIdx === 0;
                          const isSigned =
                            SIGNED_COLOR_KEYS.has(col.key) ||
                            col.format === 'signed' ||
                            col.format === 'signed_bb';
                          const color =
                            isSigned && typeof v === 'number'
                              ? v > 0
                                ? 'var(--hero)'
                                : v < 0
                                  ? 'var(--a-allin)'
                                  : undefined
                              : undefined;
                          return (
                            <td
                              key={col.key}
                              className={isFirst ? 'rep-sticky-col rep-row-lbl-cell' : 'num'}
                              style={{
                                whiteSpace: 'nowrap',
                                fontWeight: isFirst || isSigned ? 650 : undefined,
                                color,
                              }}
                            >
                              {renderGenericCell(col.key, v, lang, col.format)}
                            </td>
                          );
                        })}
                        <td className="num">
                          {uids.length > 0 ? (
                            <button
                              type="button"
                              className="pd-btn xs"
                              onClick={(e) => {
                                e.stopPropagation();
                                onOpenHands(label, uids);
                              }}
                            >
                              {fmtHandsBtnLabel(uids.length, lang)}
                            </button>
                          ) : (
                            <span className="no-data">--</span>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </div>
        </>
      ) : null}
    </div>
  );
};

/* ============================================================================
 * Dashboard Block Wrapper Card (with 1-Click Expand to 12 Columns)
 * ============================================================================ */

const DashboardBlockCard: React.FC<{
  block: DashboardBlockShape;
  blockKey: string;
  expanded: boolean;
  onToggleExpand: () => void;
  showFractions: boolean;
  showDeltas: boolean;
  compareTransposed: boolean;
  onToggleCompareTransposed: () => void;
  onOpenHands: (label: string, uids: number[]) => void;
}> = ({
  block,
  expanded,
  onToggleExpand,
  showFractions,
  showDeltas,
  compareTransposed,
  onToggleCompareTransposed,
  onOpenHands,
}) => {
  const { tr } = useI18n();
  const [selectedCombos, setSelectedCombos] = useState<string[]>([]);
  const span = expanded ? 12 : clampSpan(block.span);
  const canExpand = clampSpan(block.span) < 12;

  // KPI strip renders frameless (cards are the KPIs themselves) for razor-clean rhythm
  if (block.type === 'kpi' && Array.isArray(block.items)) {
    return (
      <div className="rep-grid-item" data-span={span}>
        <KpiBlockView items={block.items as KpiItemShape[]} onOpenHands={onOpenHands} />
      </div>
    );
  }

  // Callout renders as a sleek left-accented card directly
  if (block.type === 'callout') {
    return (
      <div className="rep-grid-item" data-span={span}>
        <div className="rep-card">
          {block.title ? (
            <div className="rep-card-head">
              <div className="rep-card-title-wrap">
                <Info size={13} style={{ color: toneColor(block.tone, 'var(--accent)'), flex: 'none' }} />
                <span className="rep-card-title">{block.title}</span>
                {block.subtitle ? <span className="rep-card-sub">{block.subtitle}</span> : null}
              </div>
              {block.badge ? <span className="pd-badge gold">{block.badge}</span> : null}
            </div>
          ) : null}
          <CalloutBlockView
            tone={block.tone}
            text={block.text}
            items={Array.isArray(block.items) ? (block.items as CalloutItemShape[]) : undefined}
          />
        </div>
      </div>
    );
  }

  const headIcon =
    block.type === 'stacked_bars' || block.type === 'bars' || block.type === 'distribution' ? (
      <BarChart3 size={13} style={{ color: toneColor(block.tone, 'var(--accent)'), flex: 'none' }} />
    ) : block.type === 'range_13x13' ? (
      <Sparkles size={13} style={{ color: toneColor(block.tone, 'var(--accent)'), flex: 'none' }} />
    ) : (
      <span className="rep-card-dot" style={{ background: toneColor(block.tone, 'var(--accent)') }} />
    );

  return (
    <div className="rep-grid-item" data-span={span}>
      <div className={`rep-card ${expanded ? 'expanded' : ''}`}>
        {block.title || block.badge || canExpand ? (
          <div className="rep-card-head">
            <div className="rep-card-title-wrap">
              {headIcon}
              {block.title ? <span className="rep-card-title">{block.title}</span> : null}
              {block.subtitle ? <span className="rep-card-sub">{block.subtitle}</span> : null}
            </div>
            <div className="rep-card-actions">
              {block.badge ? <span className="rep-card-badge">{block.badge}</span> : null}
              {canExpand ? (
                <button
                  type="button"
                  className="rep-expand-btn"
                  title={expanded ? tr('Вернуть размер в сетке', 'Restore grid width') : tr('Развернуть блок на всю ширину', 'Expand block full-width')}
                  onClick={onToggleExpand}
                >
                  {expanded ? <Minimize2 size={12} /> : <Maximize2 size={12} />}
                </button>
              ) : null}
            </div>
          </div>
        ) : null}

        {block.type === 'matrix' || block.type === 'spot_map' ? (
          <MatrixBlockView
            data={{
              row_header: block.row_header,
              baseline_row_id: block.baseline_row_id,
              col_groups: block.col_groups,
              rows: (block.rows ?? []) as MatrixRowShape[],
              cols: block.cols ?? [],
              cells: block.cells ?? {},
              row_summaries: block.row_summaries,
              col_summaries: block.col_summaries,
            }}
            compact={block.compact}
            showFractions={showFractions}
            showDeltas={showDeltas}
            onOpenHands={onOpenHands}
          />
        ) : block.type === 'stacked_bars' ? (
          <StackedBarsBlockView
            legend={block.legend}
            items={(block.items ?? []) as StackedBarRowShape[]}
            onOpenHands={onOpenHands}
          />
        ) : block.type === 'bars' ? (
          <BarsBlockView
            items={(block.items ?? []) as BarItemShape[]}
            unit={block.unit}
            baselineValue={block.baseline_value}
            baselineLabel={block.baseline_label}
            maxValue={block.max_value}
            showDeltas={showDeltas}
            onOpenHands={onOpenHands}
          />
        ) : block.type === 'distribution' ? (
          <div style={{ padding: 10 }}>
            <DistributionBlockView
              rows={(block.buckets ?? block.rows ?? []) as Array<Record<string, unknown>>}
              payload={block as unknown as Record<string, unknown>}
              isDistribution
              embedded
              onOpenHands={onOpenHands}
            />
          </div>
        ) : block.type === 'table' ? (
          <DistributionBlockView
            rows={(block.rows ?? []) as Array<Record<string, unknown>>}
            payload={block as unknown as Record<string, unknown>}
            isDistribution={false}
            embedded
            onOpenHands={onOpenHands}
          />
        ) : block.type === 'subjects_compare' && block.subjects && block.rows ? (
          <SubjectsCompareBlockView
            data={{
              reference_subject_id: block.reference_subject_id,
              subjects: block.subjects,
              rows: block.rows as SubjectsCompareRowShape[],
            }}
            showFractions={showFractions}
            showDeltas={showDeltas}
            transposed={compareTransposed}
            onToggleTransposed={onToggleCompareTransposed}
            onOpenHands={onOpenHands}
            hideInternalToolbar
          />
        ) : block.type === 'range_13x13' && block.matrix ? (
          <div style={{ padding: 10 }}>
            <RangeMatrix13x13
              matrix={block.matrix}
              selectedCombos={selectedCombos}
              onSelectCombos={setSelectedCombos}
            />
          </div>
        ) : null}
      </div>
    </div>
  );
};

/* ============================================================================
 * Main Export: ReportCanvas
 * ============================================================================ */

export const ReportCanvas: React.FC<ReportCanvasProps> = ({
  kind,
  payload,
  onOpenHands,
  showFractions,
  showDeltas,
  compareTransposed,
  onToggleCompareTransposed,
}) => {
  const [activeTabId, setActiveTabId] = useState<string>('');
  const [expandedKeys, setExpandedKeys] = useState<Record<string, boolean>>({});

  const dashboard = useMemo(() => (isDashboardPayload(payload) ? payload : null), [payload]);
  const spotMap = useMemo(() => (!dashboard && isSpotMapPayload(payload) ? payload : null), [dashboard, payload]);
  const subjectsCompare = useMemo(
    () => (!dashboard && !spotMap && isSubjectsComparePayload(payload) ? payload : null),
    [dashboard, spotMap, payload]
  );

  const genericRows = useMemo(() => {
    if (dashboard || spotMap || subjectsCompare) return null;
    const raw =
      (Array.isArray(payload.buckets) && payload.buckets) ||
      (Array.isArray(payload.rows) && payload.rows) ||
      (Array.isArray(payload.spots) && payload.spots) ||
      (Array.isArray(payload.items) && payload.items) ||
      null;
    if (!raw || raw.length === 0) return null;
    const rows = raw.filter((r): r is Record<string, unknown> => Boolean(r && typeof r === 'object'));
    return rows.length > 0 ? rows : null;
  }, [dashboard, spotMap, subjectsCompare, payload]);

  const activeDashboardBlocks = useMemo<DashboardBlockShape[]>(() => {
    if (!dashboard) return [];
    if (dashboard.tabs && dashboard.tabs.length > 0) {
      const picked = dashboard.tabs.find((t) => t.id === activeTabId) ?? dashboard.tabs[0];
      return picked.blocks ?? [];
    }
    return dashboard.blocks ?? [];
  }, [dashboard, activeTabId]);

  const effectiveTabId = useMemo(() => {
    if (!dashboard?.tabs?.length) return '';
    return dashboard.tabs.some((t) => t.id === activeTabId) ? activeTabId : dashboard.tabs[0].id;
  }, [dashboard, activeTabId]);

  if (dashboard) {
    return (
      <div className="rep-canvas">
        {(dashboard.subtitle || (dashboard.meta_tags && dashboard.meta_tags.length > 0) || (dashboard.tabs && dashboard.tabs.length > 1)) ? (
          <div className="rep-canvas-meta">
            {dashboard.tabs && dashboard.tabs.length > 1 ? (
              <div className="pd-seg" role="tablist">
                {dashboard.tabs.map((tab) => (
                  <button
                    key={tab.id}
                    type="button"
                    role="tab"
                    aria-selected={effectiveTabId === tab.id}
                    aria-pressed={effectiveTabId === tab.id}
                    onClick={() => setActiveTabId(tab.id)}
                  >
                    {tab.label}
                    {tab.badge ? <span style={{ opacity: 0.72, marginLeft: 4 }}>({tab.badge})</span> : null}
                  </button>
                ))}
              </div>
            ) : null}

            {dashboard.subtitle ? <span className="rep-canvas-subtitle">{dashboard.subtitle}</span> : null}

            {dashboard.meta_tags && dashboard.meta_tags.length > 0 ? (
              <div className="rep-meta-tags">
                {dashboard.meta_tags.map((tag, i) => (
                  <span key={i} className="rep-meta-tag">
                    {tag}
                  </span>
                ))}
              </div>
            ) : null}
          </div>
        ) : null}

        <div className="rep-grid">
          {activeDashboardBlocks.map((block, bIdx) => {
            const key = `${effectiveTabId}:${block.id ?? bIdx}`;
            return (
              <DashboardBlockCard
                key={key}
                block={block}
                blockKey={key}
                expanded={Boolean(expandedKeys[key])}
                onToggleExpand={() =>
                  setExpandedKeys((prev) => ({ ...prev, [key]: !prev[key] }))
                }
                showFractions={showFractions}
                showDeltas={showDeltas}
                compareTransposed={compareTransposed}
                onToggleCompareTransposed={onToggleCompareTransposed}
                onOpenHands={onOpenHands}
              />
            );
          })}
        </div>
      </div>
    );
  }

  if (spotMap) {
    return (
      <div className="rep-canvas">
        {spotMap.subject_label ? (
          <div className="rep-canvas-meta">
            <span className="rep-canvas-subtitle">{spotMap.subject_label}</span>
          </div>
        ) : null}
        <div className="rep-card">
          <MatrixBlockView
            data={spotMap}
            showFractions={showFractions}
            showDeltas={showDeltas}
            onOpenHands={onOpenHands}
          />
        </div>
      </div>
    );
  }

  if (subjectsCompare) {
    return (
      <div className="rep-canvas">
        <SubjectsCompareBlockView
          data={subjectsCompare}
          showFractions={showFractions}
          showDeltas={showDeltas}
          transposed={compareTransposed}
          onToggleTransposed={onToggleCompareTransposed}
          onOpenHands={onOpenHands}
        />
      </div>
    );
  }

  if (genericRows) {
    const isDist = kind === 'distribution' || Array.isArray(payload.buckets);
    return (
      <div className="rep-canvas">
        <DistributionBlockView
          rows={genericRows}
          payload={payload}
          isDistribution={isDist}
          onOpenHands={onOpenHands}
        />
      </div>
    );
  }

  return (
    <pre className="console-out" style={{ maxHeight: 520 }}>
      {JSON.stringify(payload, null, 2)}
    </pre>
  );
};

/* ============================================================================
 * Compact Header Controls Helper (n/N + Δ toggles used in ResearchView header)
 * ============================================================================ */

export const ReportDisplayToggles: React.FC<{
  showFractions: boolean;
  onToggleFractions: () => void;
  showDeltas: boolean;
  onToggleDeltas: () => void;
}> = ({ showFractions, onToggleFractions, showDeltas, onToggleDeltas }) => {
  const { tr } = useI18n();
  return (
    <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
      <button
        type="button"
        className={`pd-btn xs ${showDeltas ? 'active' : 'ghost'}`}
        aria-pressed={showDeltas}
        onClick={onToggleDeltas}
        title={tr('Показывать отклонение Δ от эталона/базы в ячейках', 'Show Δ deviation vs baseline inside cells')}
      >
        <TrendingUp size={12} />
        Δ
      </button>
      <button
        type="button"
        className={`pd-btn xs ${showFractions ? 'active' : 'ghost'}`}
        aria-pressed={showFractions}
        onClick={onToggleFractions}
        title={tr('Показывать точные выборки n/N под цифрами в каждой ячейке', 'Show exact n/N counts under numbers in every cell')}
      >
        <Hash size={12} />
        n/N
      </button>
    </div>
  );
};
