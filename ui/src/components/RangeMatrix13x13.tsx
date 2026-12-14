import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Check, ChevronDown, Copy } from 'lucide-react';
import type { HandSet, MatrixCellDto, RangeMatrixDto } from '../api/types';
import { useI18n } from '../i18n';
import { useTheme } from '../theme';
import { comboLabelAt, comboMultiplicityAt } from '../utils/cards';
import { registerEscapeHandler } from '../utils/escapeStack';
import { fmtInt, fmtNum, fmtSigned, fmtSignedBb } from '../utils/format';

type MatrixDisplayMode = 'pct' | 'hands' | 'ev';
type CopyFormatKind = 'weighted_1' | 'weighted_5' | 'unweighted_50';

interface ComputedMatrixCell {
  idx: number;
  row: number;
  col: number;
  label: string;
  maxCombos: 6 | 4 | 12;
  cell: MatrixCellDto | null;
  count: number;
  opps: number;
  density: number;
  /** Normalized presence in [0, 1] relative to max(count / maxCombos) across the 169 hand classes. */
  weight: number;
  /** Normalized presence percentage [0, 100]. */
  presencePct: number;
  /** Raw sample ratio in [0, 1] relative to max(count) across the 169 hand classes (unnormalized). */
  rawWeight: number;
  /** Effective weighted combos in [0, maxCombos] (used for total range size & solver copy). */
  effCombos: number;
  evMean: number | null;
}

interface RangeMatrix13x13Props {
  matrix: RangeMatrixDto;
  handSet?: HandSet;
  selectedCombos: string[];
  onSelectCombos: (combos: string[]) => void;
}

/** Map a canonical combo label (e.g. `AA`, `AKs`, `A5o`) back to its 0..168 matrix index `(row, col)`. */
const LABEL_TO_POS = new Map<string, { idx: number; row: number; col: number }>();
for (let r = 0; r < 13; r++) {
  for (let c = 0; c < 13; c++) {
    LABEL_TO_POS.set(comboLabelAt(r, c), { idx: r * 13 + c, row: r, col: c });
  }
}

/**
 * Formats a group of selected 13x13 hand classes into a compact, poker-natural label:
 * - 1 hand -> `J2o`
 * - Exact rectangle -> `A5o..J2o (16)`
 * - 2–4 hands -> `AA, KK, A5s`
 * - 5+ scattered hands -> `AA, KK, QQ +5`
 */
export function summarizeComboSelection(labels: string[]): string {
  if (labels.length === 0) return '';
  if (labels.length === 1) return labels[0];

  const coords = labels
    .map((l) => LABEL_TO_POS.get(l))
    .filter((p): p is { idx: number; row: number; col: number } => p != null);
  if (coords.length === labels.length && coords.length >= 2) {
    let minR = 13;
    let maxR = -1;
    let minC = 13;
    let maxC = -1;
    for (const p of coords) {
      if (p.row < minR) minR = p.row;
      if (p.row > maxR) maxR = p.row;
      if (p.col < minC) minC = p.col;
      if (p.col > maxC) maxC = p.col;
    }
    const rectArea = (maxR - minR + 1) * (maxC - minC + 1);
    if (rectArea === coords.length) {
      const topLeft = comboLabelAt(minR, minC);
      const bottomRight = comboLabelAt(maxR, maxC);
      return `${topLeft}..${bottomRight} (${coords.length})`;
    }
  }

  if (labels.length <= 4) return labels.join(', ');
  return `${labels.slice(0, 3).join(', ')} +${labels.length - 3}`;
}

function rectComboLabels(r0: number, c0: number, r1: number, c1: number): string[] {
  const minR = Math.min(r0, r1);
  const maxR = Math.max(r0, r1);
  const minC = Math.min(c0, c1);
  const maxC = Math.max(c0, c1);
  const out: string[] = [];
  for (let r = minR; r <= maxR; r++) {
    for (let c = minC; c <= maxC; c++) {
      out.push(comboLabelAt(r, c));
    }
  }
  return out;
}

function sortCombosCanonical(labels: Iterable<string>): string[] {
  const uniq = Array.from(new Set(labels));
  uniq.sort((a, b) => (LABEL_TO_POS.get(a)?.idx ?? 999) - (LABEL_TO_POS.get(b)?.idx ?? 999));
  return uniq;
}

async function copyTextReliable(text: string): Promise<boolean> {
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fallback below for restricted WebView2 focus contexts
    }
  }
  try {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.left = '-9999px';
    ta.style.top = '0';
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand('copy');
    document.body.removeChild(ta);
    return ok;
  } catch {
    return false;
  }
}

/**
 * Serializes 13×13 range weights into canonical poker solver syntax
 * (`AA,KK,QQ:0.95,AKs:0.84,...`) accepted by GTO Wizard, PioSolver, HRC, Flopzilla Pro, Hand2Note, Equilab.
 * Ordering: Pocket pairs (AA..22) -> Suited (AKs..32s) -> Offsuit (AKo..32o).
 */
function buildRangeString(
  cells: ComputedMatrixCell[],
  kind: CopyFormatKind
): { text: string; handClasses: number; combos: number } {
  const ordered: ComputedMatrixCell[] = [];
  // 1. Pairs AA..22
  for (let r = 0; r < 13; r++) {
    ordered.push(cells[r * 13 + r]);
  }
  // 2. Suited AKs..32s
  for (let r = 0; r < 13; r++) {
    for (let c = r + 1; c < 13; c++) {
      ordered.push(cells[r * 13 + c]);
    }
  }
  // 3. Offsuit AKo..32o
  for (let c = 0; c < 13; c++) {
    for (let r = c + 1; r < 13; r++) {
      ordered.push(cells[r * 13 + c]);
    }
  }

  const parts: string[] = [];
  let combos = 0;
  for (const item of ordered) {
    if (item.count <= 0 || item.weight <= 0) continue;
    const rounded = Math.round(item.weight * 100) / 100;
    if (kind === 'unweighted_50') {
      if (item.weight >= 0.5) {
        parts.push(item.label);
        combos += item.maxCombos;
      }
      continue;
    }
    const minW = kind === 'weighted_5' ? 0.05 : 0.01;
    if (rounded < minW) continue;
    combos += rounded * item.maxCombos;
    if (rounded >= 1) {
      parts.push(item.label);
    } else {
      const wStr = Number(rounded.toFixed(2)).toString();
      parts.push(`${item.label}:${wStr}`);
    }
  }

  return { text: parts.join(','), handClasses: parts.length, combos };
}

function fmtCellPresence(pct: number, count: number): string {
  if (count <= 0) return '';
  if (pct < 0.5) return '<1%';
  return `${Math.round(pct)}%`;
}

function fmtCellRawCount(count: number): string {
  if (count <= 0) return '';
  if (count < 1000) return `${count}`;
  if (count < 10_000) return `${(count / 1000).toFixed(1)}k`;
  if (count < 1_000_000) return `${Math.round(count / 1000)}k`;
  return `${(count / 1_000_000).toFixed(1)}M`;
}

function fmtCellEv(ev: number | null): string {
  if (ev == null) return '';
  const abs = Math.abs(ev);
  const digits = abs >= 10 ? 0 : 1;
  return fmtSigned(ev, digits);
}

export const RangeMatrix13x13: React.FC<RangeMatrix13x13Props> = ({
  matrix,
  handSet = 'action',
  selectedCombos,
  onSelectCombos,
}) => {
  const { tr } = useI18n();
  const { theme } = useTheme();
  const [displayMode, setDisplayMode] = useState<MatrixDisplayMode>('hands');
  const [hovered, setHovered] = useState<ComputedMatrixCell | null>(null);
  const [copyMenuOpen, setCopyMenuOpen] = useState(false);
  const [copiedFeedback, setCopiedFeedback] = useState<string | null>(null);
  const [dragBox, setDragBox] = useState<{
    r0: number;
    c0: number;
    r1: number;
    c1: number;
    additive: boolean;
  } | null>(null);
  const copyMenuRef = useRef<HTMLDivElement | null>(null);
  const copyTimerRef = useRef<number | null>(null);
  const anchorRef = useRef<{ row: number; col: number } | null>(null);
  const dragRef = useRef<{
    r0: number;
    c0: number;
    r1: number;
    c1: number;
    moved: boolean;
    additive: boolean;
    shift: boolean;
  } | null>(null);
  const selectedCombosRef = useRef<string[]>(selectedCombos);
  selectedCombosRef.current = selectedCombos;
  const onSelectCombosRef = useRef(onSelectCombos);
  onSelectCombosRef.current = onSelectCombos;

  const selectedSet = useMemo(() => new Set(selectedCombos), [selectedCombos]);
  const selectionSummary = useMemo(() => summarizeComboSelection(selectedCombos), [selectedCombos]);

  // Reset Shift-anchor when selection is cleared externally
  useEffect(() => {
    if (selectedCombos.length === 0) {
      anchorRef.current = null;
    }
  }, [selectedCombos.length]);

  useEffect(() => {
    const handleWindowMouseUp = () => {
      const drag = dragRef.current;
      if (!drag) return;
      dragRef.current = null;
      setDragBox(null);

      const cur = selectedCombosRef.current;
      const emit = onSelectCombosRef.current;

      if (drag.moved) {
        const rect = rectComboLabels(drag.r0, drag.c0, drag.r1, drag.c1);
        anchorRef.current = { row: drag.r1, col: drag.c1 };
        if (drag.additive) {
          emit(sortCombosCanonical([...cur, ...rect]));
        } else {
          emit(rect);
        }
        return;
      }

      const clickedLabel = comboLabelAt(drag.r0, drag.c0);
      if (drag.shift && anchorRef.current) {
        const rect = rectComboLabels(anchorRef.current.row, anchorRef.current.col, drag.r0, drag.c0);
        if (drag.additive) {
          emit(sortCombosCanonical([...cur, ...rect]));
        } else {
          emit(rect);
        }
        return;
      }

      if (drag.additive) {
        anchorRef.current = { row: drag.r0, col: drag.c0 };
        if (cur.includes(clickedLabel)) {
          emit(cur.filter((l) => l !== clickedLabel));
        } else {
          emit(sortCombosCanonical([...cur, clickedLabel]));
        }
        return;
      }

      if (cur.length === 1 && cur[0] === clickedLabel) {
        anchorRef.current = null;
        emit([]);
      } else {
        anchorRef.current = { row: drag.r0, col: drag.c0 };
        emit([clickedLabel]);
      }
    };

    window.addEventListener('mouseup', handleWindowMouseUp);
    return () => window.removeEventListener('mouseup', handleWindowMouseUp);
  }, []);

  useEffect(() => {
    if (!copyMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (copyMenuRef.current && !copyMenuRef.current.contains(e.target as Node)) {
        setCopyMenuOpen(false);
      }
    };
    const unregEsc = registerEscapeHandler(() => setCopyMenuOpen(false));
    window.addEventListener('mousedown', onDown);
    return () => {
      unregEsc();
      window.removeEventListener('mousedown', onDown);
    };
  }, [copyMenuOpen]);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current != null) window.clearTimeout(copyTimerRef.current);
    };
  }, []);

  const computed = useMemo(() => {
    const byLabel = new Map<string, MatrixCellDto>();
    for (const c of matrix.cells) {
      byLabel.set(c.label, c);
    }

    const raw: Array<{
      idx: number;
      row: number;
      col: number;
      label: string;
      maxCombos: 6 | 4 | 12;
      cell: MatrixCellDto | null;
      count: number;
      opps: number;
      density: number;
      evMean: number | null;
    }> = [];

    let maxDensity = 0;
    let anchorLabel: string | null = null;
    let maxRawCount = 0;
    let rawAnchorLabel: string | null = null;
    let totalRangeHands = 0;
    let maxAbsEv = 1;

    for (let idx = 0; idx < 169; idx++) {
      const row = Math.floor(idx / 13);
      const col = idx % 13;
      const label = comboLabelAt(row, col);
      const maxCombos = comboMultiplicityAt(row, col);
      const cell = byLabel.get(label) ?? null;
      const opps = cell?.opps ?? 0;
      const count = !cell
        ? 0
        : handSet === 'action'
          ? cell.actions
          : handSet === 'miss'
            ? Math.max(0, cell.opps - cell.actions)
            : cell.opps;
      const density = count / maxCombos;
      const cellEvMean = !cell || count === 0
        ? null
        : handSet === 'action'
          ? (cell.action_ev_bb_mean ?? cell.ev_bb_mean ?? null)
          : handSet === 'miss'
            ? (cell.miss_ev_bb_mean ?? cell.ev_bb_mean ?? null)
            : (cell.ev_bb_mean ?? null);
      totalRangeHands += count;
      if (density > maxDensity) {
        maxDensity = density;
        anchorLabel = label;
      }
      if (count > maxRawCount) {
        maxRawCount = count;
        rawAnchorLabel = label;
      }
      if (cellEvMean != null && Math.abs(cellEvMean) > maxAbsEv) {
        maxAbsEv = Math.abs(cellEvMean);
      }
      raw.push({ idx, row, col, label, maxCombos, cell, count, opps, density, evMean: cellEvMean });
    }

    let totalCombos = 0;
    const cells: ComputedMatrixCell[] = raw.map((item) => {
      const weight = maxDensity > 0 && item.count > 0 ? Math.min(1, item.density / maxDensity) : 0;
      const rawWeight = maxRawCount > 0 && item.count > 0 ? Math.min(1, item.count / maxRawCount) : 0;
      const presencePct = weight * 100;
      const effCombos = weight * item.maxCombos;
      totalCombos += effCombos;
      return {
        ...item,
        weight,
        presencePct,
        rawWeight,
        effCombos,
      };
    });

    const totalRangePct = (totalCombos / 1326) * 100;
    return {
      cells,
      maxDensity,
      anchorLabel,
      maxRawCount,
      rawAnchorLabel,
      totalRangeHands,
      totalCombos,
      totalRangePct,
      maxAbsEv,
    };
  }, [matrix.cells, handSet]);

  const selectedStats = useMemo(() => {
    if (selectedCombos.length <= 1) return null;
    let hands = 0;
    let effCombos = 0;
    let evWeightedSum = 0;
    let evHands = 0;
    for (const item of computed.cells) {
      if (!selectedSet.has(item.label)) continue;
      hands += item.count;
      effCombos += item.effCombos;
      if (item.evMean != null && item.count > 0) {
        evWeightedSum += item.evMean * item.count;
        evHands += item.count;
      }
    }
    return {
      classes: selectedCombos.length,
      hands,
      effCombos,
      rangePct: (effCombos / 1326) * 100,
      evMean: evHands > 0 ? evWeightedSum / evHands : null,
    };
  }, [computed.cells, selectedCombos.length, selectedSet]);

  const copyPresets = useMemo(
    () => ({
      weighted_1: buildRangeString(computed.cells, 'weighted_1'),
      weighted_5: buildRangeString(computed.cells, 'weighted_5'),
      unweighted_50: buildRangeString(computed.cells, 'unweighted_50'),
    }),
    [computed.cells]
  );

  const handleCopyRange = async (kind: CopyFormatKind) => {
    const built = copyPresets[kind];
    setCopyMenuOpen(false);
    if (!built.text) return;
    const ok = await copyTextReliable(built.text);
    if (!ok) return;
    setCopiedFeedback(`${built.handClasses}`);
    if (copyTimerRef.current != null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => setCopiedFeedback(null), 1900);
  };

  const handleCopySelected = async () => {
    setCopyMenuOpen(false);
    if (selectedCombos.length === 0) return;
    const text = selectedCombos.join(',');
    const ok = await copyTextReliable(text);
    if (!ok) return;
    setCopiedFeedback(`${selectedCombos.length}`);
    if (copyTimerRef.current != null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => setCopiedFeedback(null), 1900);
  };

  return (
    <div className="ins-section">
      <div className="ins-sec-head" style={{ gap: 6, flexWrap: 'wrap' }}>
        <span className="ins-sec-title">
          {tr('Матрица рук 13×13', '13×13 Hand Matrix')}{' '}
          <span className="dim" style={{ fontWeight: 500 }}>
            · {fmtInt(computed.totalRangeHands)} {tr('рук', 'hands')}
            {computed.totalCombos > 0
              ? ` · ${fmtNum(computed.totalCombos, 1)} ${tr('комб', 'combos')} (${fmtNum(computed.totalRangePct, 1)}%)`
              : ''}
          </span>
        </span>

        <div style={{ display: 'flex', alignItems: 'center', gap: 5, flexWrap: 'wrap' }}>
          {selectedCombos.length > 0 ? (
            <button
              type="button"
              className="pd-btn xs ghost"
              style={{ color: 'var(--accent)' }}
              onClick={() => onSelectCombos([])}
              title={selectedCombos.join(', ')}
            >
              × {selectionSummary}
            </button>
          ) : null}

          {/* Copy range split-button (1-click universal weighted syntax + clean presets menu) */}
          <div className="matrix-copy-group" ref={copyMenuRef}>
            <button
              type="button"
              className={`pd-btn xs ${copiedFeedback ? 'active' : ''}`}
              disabled={!copyPresets.weighted_1.text}
              onClick={() => void handleCopyRange('weighted_1')}
              title={tr(
                'Скопировать диапазон с весами (AA,KK,AKs:0.84,…) — вставляется в GTO Wizard, PioSolver, HRC, Flopzilla Pro, Hand2Note',
                'Copy weighted range (AA,KK,AKs:0.84,…) — pastes directly into GTO Wizard, PioSolver, HRC, Flopzilla Pro, Hand2Note'
              )}
            >
              {copiedFeedback ? <Check size={12} /> : <Copy size={12} />}
              <span>
                {copiedFeedback
                  ? tr('Скопировано', 'Copied')
                  : tr('Копировать', 'Copy')}
              </span>
            </button>
            <button
              type="button"
              className={`pd-btn xs icon-only ${copyMenuOpen ? 'active' : ''}`}
              disabled={!copyPresets.weighted_1.text}
              aria-label={tr('Формат копирования диапазона', 'Range copy format')}
              aria-expanded={copyMenuOpen}
              onClick={() => setCopyMenuOpen((v) => !v)}
            >
              <ChevronDown size={11} />
            </button>
            {copyMenuOpen ? (
              <div className="pop-menu-popover matrix-copy-popover">
                {selectedCombos.length > 0 ? (
                  <button
                    type="button"
                    className="pop-menu-item"
                    onClick={() => void handleCopySelected()}
                  >
                    <span className="matrix-copy-opt">
                      <b>
                        {tr(
                          `Выделенная группа (${selectedCombos.length})`,
                          `Selected group (${selectedCombos.length})`
                        )}
                      </b>
                      <small>{selectionSummary}</small>
                    </span>
                  </button>
                ) : null}
                <button
                  type="button"
                  className="pop-menu-item"
                  disabled={!copyPresets.weighted_1.text}
                  onClick={() => void handleCopyRange('weighted_1')}
                >
                  <span className="matrix-copy-opt">
                    <b>{tr('С весами (все ≥ 1%)', 'Weighted (all ≥ 1%)')}</b>
                    <small>
                      GTO Wizard · Pio · HRC · Flopzilla ({copyPresets.weighted_1.handClasses}{' '}
                      {tr('рук', 'hands')} · {fmtNum(copyPresets.weighted_1.combos, 0)}{' '}
                      {tr('комб', 'c')})
                    </small>
                  </span>
                </button>
                <button
                  type="button"
                  className="pop-menu-item"
                  disabled={!copyPresets.weighted_5.text}
                  onClick={() => void handleCopyRange('weighted_5')}
                >
                  <span className="matrix-copy-opt">
                    <b>{tr('С весами без шума (≥ 5%)', 'Weighted clean (≥ 5%)')}</b>
                    <small>
                      {tr('Отсечь редкие выбросы < 5%', 'Trim rare < 5% outliers')} (
                      {copyPresets.weighted_5.handClasses} {tr('рук', 'hands')} ·{' '}
                      {fmtNum(copyPresets.weighted_5.combos, 0)} {tr('комб', 'c')})
                    </small>
                  </span>
                </button>
                <button
                  type="button"
                  className="pop-menu-item"
                  disabled={!copyPresets.unweighted_50.text}
                  onClick={() => void handleCopyRange('unweighted_50')}
                >
                  <span className="matrix-copy-opt">
                    <b>{tr('Без весов (ядро ≥ 50%)', 'Unweighted (core ≥ 50%)')}</b>
                    <small>
                      Equilab · {tr('текст', 'plain text')} ({copyPresets.unweighted_50.handClasses}{' '}
                      {tr('рук', 'hands')} · {fmtNum(copyPresets.unweighted_50.combos, 0)}{' '}
                      {tr('комб', 'c')})
                    </small>
                  </span>
                </button>
              </div>
            ) : null}
          </div>

          <div
            className="pd-seg"
            role="group"
            aria-label={tr('Режим отображения матрицы', 'Matrix display mode')}
          >
            <button
              type="button"
              aria-pressed={displayMode === 'hands'}
              onClick={() => setDisplayMode('hands')}
              title={tr(
                'Фактическое количество рук (семплов) в диапазоне без нормализации',
                'Raw observed hand count (samples) in range without normalization'
              )}
            >
              {tr('Руки', 'Hands')}
            </button>
            <button
              type="button"
              aria-pressed={displayMode === 'pct'}
              onClick={() => setDisplayMode('pct')}
              title={tr(
                'Вес руки в диапазоне (%) относительно самой частой руки с учётом 6 / 4 / 12 комб (не частота действия)',
                'Range density weight (%) normalized to the most frequent hand per 6 / 4 / 12 combos (not action frequency)'
              )}
            >
              {tr('Вес %', 'Weight %')}
            </button>
            <button
              type="button"
              aria-pressed={displayMode === 'ev'}
              onClick={() => setDisplayMode('ev')}
              title={tr('Среднее EV решения по руке (bb)', 'Mean decision EV per hand (bb)')}
            >
              EV
            </button>
          </div>
        </div>
      </div>

      <div className="matrix-wrap">
        <div
          className="matrix-grid"
          role="grid"
          aria-label={tr('Матрица карманных рук 13 на 13', '13 by 13 pocket hand matrix')}
        >
          {computed.cells.map((item) => {
            const isSelected = selectedSet.has(item.label);
            const inDragPreview =
              dragBox != null &&
              item.row >= Math.min(dragBox.r0, dragBox.r1) &&
              item.row <= Math.max(dragBox.r0, dragBox.r1) &&
              item.col >= Math.min(dragBox.c0, dragBox.c1) &&
              item.col <= Math.max(dragBox.c0, dragBox.c1);
            const hasHands = item.count > 0;
            const w = displayMode === 'hands' ? item.rawWeight : item.weight;

            let bg =
              theme === 'light'
                ? '#eceae3'
                : theme === 'neon'
                  ? '#0b1022'
                  : theme === 'aqua'
                    ? '#111c20'
                    : '#15181c';
            let fg =
              theme === 'light'
                ? '#989da6'
                : theme === 'neon'
                  ? '#3d4c73'
                  : theme === 'aqua'
                    ? '#4d6f74'
                    : '#4c525b';
            let subFg =
              theme === 'light'
                ? '#a6abb3'
                : theme === 'neon'
                  ? '#344166'
                  : theme === 'aqua'
                    ? '#416065'
                    : '#454b54';
            let textShadow: string | undefined;
            let fillHeightPct = 0;
            let fillBg = 'transparent';

            if (hasHands) {
              if (displayMode === 'ev') {
                if (item.evMean != null) {
                  const norm = Math.min(1, Math.abs(item.evMean) / computed.maxAbsEv);
                  const alpha = 0.14 + norm * 0.74;
                  if (theme === 'light') {
                    bg =
                      item.evMean >= 0
                        ? `rgba(21, 128, 82, ${alpha.toFixed(2)})`
                        : `rgba(207, 52, 62, ${alpha.toFixed(2)})`;
                    fg = alpha >= 0.5 ? '#ffffff' : '#17191c';
                    subFg = alpha >= 0.5 ? 'rgba(255, 255, 255, 0.88)' : 'rgba(23, 25, 28, 0.75)';
                  } else if (theme === 'neon') {
                    bg =
                      item.evMean >= 0
                        ? `rgba(0, 245, 160, ${alpha.toFixed(2)})`
                        : `rgba(255, 61, 129, ${alpha.toFixed(2)})`;
                    fg = alpha >= 0.58 ? '#041218' : '#edf3ff';
                    subFg = alpha >= 0.58 ? 'rgba(4, 18, 24, 0.86)' : 'rgba(237, 243, 255, 0.84)';
                  } else if (theme === 'aqua') {
                    bg =
                      item.evMean >= 0
                        ? `rgba(76, 224, 166, ${alpha.toFixed(2)})`
                        : `rgba(242, 109, 125, ${alpha.toFixed(2)})`;
                    fg = alpha >= 0.6 ? '#071e22' : '#eaf6f6';
                    subFg = alpha >= 0.6 ? 'rgba(7, 30, 34, 0.86)' : 'rgba(234, 246, 246, 0.84)';
                  } else {
                    bg =
                      item.evMean >= 0
                        ? `rgba(47, 174, 122, ${alpha.toFixed(2)})`
                        : `rgba(242, 119, 122, ${alpha.toFixed(2)})`;
                    fg = alpha >= 0.64 ? '#0d1512' : '#f4f1ea';
                    subFg = alpha >= 0.64 ? 'rgba(13, 21, 18, 0.85)' : 'rgba(244, 241, 234, 0.84)';
                  }
                } else if (theme === 'light') {
                  bg = '#e5e2da';
                  fg = '#565c66';
                  subFg = '#747a84';
                } else if (theme === 'neon') {
                  bg = '#111936';
                  fg = '#8b9cc4';
                  subFg = '#63739c';
                } else if (theme === 'aqua') {
                  bg = '#162429';
                  fg = '#9ab9bc';
                  subFg = '#67878b';
                } else {
                  bg = '#1b1f24';
                  fg = '#9aa0a8';
                  subFg = '#767c85';
                }
              } else {
                // Proportional bottom-up fill bar + sharp intensity ramp tailored to each theme
                fillHeightPct = Math.max(0, Math.min(100, w * 100));
                if (theme === 'light') {
                  if (w < 0.05) {
                    bg = '#efede6';
                    fillBg = '#e5b96f';
                    fg = '#6f7580';
                    subFg = '#8b919c';
                  } else if (w < 0.25) {
                    bg = '#f3efe6';
                    fillBg = '#e5ad52';
                    fg = '#25282e';
                    subFg = '#555b65';
                  } else if (w < 0.6) {
                    bg = '#f5efe2';
                    fillBg = '#d99329';
                    fg = '#1d160c';
                    subFg = '#4a381d';
                  } else if (w < 0.85) {
                    bg = '#f5ebd8';
                    fillBg = '#c47812';
                    fg = '#ffffff';
                    subFg = 'rgba(255, 250, 240, 0.9)';
                    textShadow = '0 1px 2px rgba(70, 35, 0, 0.55)';
                  } else {
                    bg = '#edd9b8';
                    fillBg = '#a85f08';
                    fg = '#ffffff';
                    subFg = 'rgba(255, 248, 235, 0.92)';
                    textShadow = '0 1px 2px rgba(55, 25, 0, 0.45)';
                  }
                } else if (theme === 'neon') {
                  if (w < 0.05) {
                    bg = '#0c1226';
                    fillBg = '#0f5c7a';
                    fg = '#7688b5';
                    subFg = '#566791';
                  } else if (w < 0.25) {
                    bg = '#0e162f';
                    fillBg = '#0c7a9e';
                    fg = '#cfe2ff';
                    subFg = '#94b1e0';
                    textShadow = '0 1px 2px rgba(2, 6, 18, 0.85)';
                  } else if (w < 0.6) {
                    bg = '#101a38';
                    fillBg = '#08a4c7';
                    fg = '#f0f9ff';
                    subFg = '#cdefff';
                    textShadow = '0 1px 2px rgba(2, 6, 18, 0.85)';
                  } else if (w < 0.85) {
                    bg = '#122142';
                    fillBg = '#00c9e8';
                    fg = '#ffffff';
                    subFg = '#e6fbff';
                    textShadow = '0 1px 2px rgba(0, 20, 35, 0.78)';
                  } else {
                    bg = '#0b2538';
                    fillBg = '#00e5ff';
                    fg = '#031520';
                    subFg = 'rgba(3, 21, 32, 0.84)';
                  }
                } else if (theme === 'aqua') {
                  if (w < 0.05) {
                    bg = '#101a1e';
                    fillBg = '#24585f';
                    fg = '#7a9ea2';
                    subFg = '#56787c';
                  } else if (w < 0.25) {
                    bg = '#132025';
                    fillBg = '#317b82';
                    fg = '#d4eded';
                    subFg = '#9ac6c9';
                    textShadow = '0 1px 2px rgba(4, 14, 16, 0.85)';
                  } else if (w < 0.6) {
                    bg = '#15252b';
                    fillBg = '#49a3a8';
                    fg = '#eefafa';
                    subFg = '#cbeceb';
                    textShadow = '0 1px 2px rgba(4, 16, 18, 0.85)';
                  } else if (w < 0.85) {
                    bg = '#182b32';
                    fillBg = '#68bec2';
                    fg = '#062024';
                    subFg = 'rgba(6, 32, 36, 0.82)';
                  } else {
                    bg = '#19323a';
                    fillBg = '#85ced1';
                    fg = '#071e22';
                    subFg = 'rgba(7, 30, 34, 0.84)';
                  }
                } else {
                  if (w < 0.05) {
                    bg = '#171b1f';
                    fillBg = '#9b6b28';
                    fg = '#848992';
                    subFg = '#686e77';
                  } else if (w < 0.25) {
                    bg = '#191d22';
                    fillBg = '#b57b28';
                    fg = '#d6d2c9';
                    subFg = '#a9a59c';
                    textShadow = '0 1px 2px rgba(0, 0, 0, 0.85)';
                  } else if (w < 0.6) {
                    bg = '#1b1f25';
                    fillBg = '#cf8f2e';
                    fg = '#f6f2ea';
                    subFg = '#e8dec9';
                    textShadow = '0 1px 2px rgba(0, 0, 0, 0.9)';
                  } else if (w < 0.85) {
                    bg = '#1d2127';
                    fillBg = '#df9e3a';
                    fg = '#ffffff';
                    subFg = '#fff4de';
                    textShadow = '0 1px 2px rgba(0, 0, 0, 0.85)';
                  } else {
                    bg = '#241e15';
                    fillBg = '#e8ad4a';
                    fg = '#151007';
                    subFg = 'rgba(21, 16, 7, 0.82)';
                  }
                }
              }
            }

            const subText =
              displayMode === 'pct'
                ? fmtCellPresence(item.presencePct, item.count)
                : displayMode === 'hands'
                  ? fmtCellRawCount(item.count)
                  : hasHands
                    ? fmtCellEv(item.evMean)
                    : '';

            const tooltip = hasHands
              ? tr(
                  `${item.label} (${item.maxCombos} комб): ${fmtInt(item.count)} рук (${fmtInt(item.cell?.actions ?? 0)}/${fmtInt(item.opps)}) · присутствие ${fmtNum(item.presencePct, 1)}% · EV ${fmtSignedBb(item.evMean)}`,
                  `${item.label} (${item.maxCombos} combos): ${fmtInt(item.count)} hands (${fmtInt(item.cell?.actions ?? 0)}/${fmtInt(item.opps)}) · presence ${fmtNum(item.presencePct, 1)}% · EV ${fmtSignedBb(item.evMean)}`
                )
              : `${item.label} (${item.maxCombos} ${tr('комб', 'combos')}): ${tr('нет рук', 'no hands')}`;

            return (
              <button
                key={item.label}
                type="button"
                data-combo={item.label}
                className={`m-cell ${!hasHands ? 'empty' : ''} ${isSelected ? 'active' : ''} ${inDragPreview ? 'drag-preview' : ''}`}
                style={{ background: bg, color: fg }}
                onMouseDown={(e) => {
                  if (e.button !== 0) return;
                  e.preventDefault();
                  dragRef.current = {
                    r0: item.row,
                    c0: item.col,
                    r1: item.row,
                    c1: item.col,
                    moved: false,
                    additive: e.ctrlKey || e.metaKey,
                    shift: e.shiftKey,
                  };
                }}
                onMouseEnter={() => {
                  setHovered(item);
                  const d = dragRef.current;
                  if (d) {
                    if (item.row !== d.r0 || item.col !== d.c0) {
                      d.moved = true;
                    }
                    d.r1 = item.row;
                    d.c1 = item.col;
                    if (d.moved) {
                      setDragBox({
                        r0: d.r0,
                        c0: d.c0,
                        r1: d.r1,
                        c1: d.c1,
                        additive: d.additive,
                      });
                    }
                  }
                }}
                onMouseLeave={() => setHovered(null)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    if (e.shiftKey && anchorRef.current) {
                      onSelectCombos(
                        rectComboLabels(anchorRef.current.row, anchorRef.current.col, item.row, item.col)
                      );
                    } else if (e.ctrlKey || e.metaKey) {
                      anchorRef.current = { row: item.row, col: item.col };
                      onSelectCombos(
                        selectedSet.has(item.label)
                          ? selectedCombos.filter((l) => l !== item.label)
                          : sortCombosCanonical([...selectedCombos, item.label])
                      );
                    } else if (selectedCombos.length === 1 && selectedCombos[0] === item.label) {
                      anchorRef.current = null;
                      onSelectCombos([]);
                    } else {
                      anchorRef.current = { row: item.row, col: item.col };
                      onSelectCombos([item.label]);
                    }
                  }
                }}
                title={tooltip}
              >
                {displayMode !== 'ev' && fillHeightPct > 0 ? (
                  <span
                    className="m-cell-fill"
                    aria-hidden="true"
                    style={{ height: `${fillHeightPct.toFixed(1)}%`, background: fillBg }}
                  />
                ) : null}
                <span className="m-cell-lbl" style={textShadow ? { textShadow } : undefined}>
                  {item.label}
                </span>
                {subText ? (
                  <span
                    className="m-cell-sub"
                    style={{ color: subFg, ...(textShadow ? { textShadow } : {}) }}
                  >
                    {subText}
                  </span>
                ) : null}
              </button>
            );
          })}
        </div>

        <div className="matrix-footer">
          {hovered && hovered.count > 0 ? (
            <>
              <span className="matrix-hover-main">
                <b style={{ color: 'var(--text)' }}>{hovered.label}</b>
                {' · '}
                <b style={{ color: 'var(--accent)' }}>{fmtInt(hovered.count)} {tr('рук', 'hands')}</b>
                {' · '}
                {fmtNum(hovered.presencePct, 1)}% ({hovered.maxCombos} {tr('комб', 'c')})
              </span>
              <span className="matrix-hover-ev">
                EV{' '}
                <b
                  style={{
                    color:
                      hovered.evMean == null
                        ? 'var(--faint)'
                        : hovered.evMean >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtSignedBb(hovered.evMean)}
                </b>
              </span>
            </>
          ) : hovered ? (
            <span className="faint">
              <b style={{ color: 'var(--dim)' }}>{hovered.label}</b> ({hovered.maxCombos}{' '}
              {tr('комб', 'combos')}) · {tr('нет рук в диапазоне', 'not in range')}
            </span>
          ) : selectedStats ? (
            <>
              <span className="matrix-hover-main">
                <b style={{ color: 'var(--accent)' }}>{selectionSummary}</b>
                {' · '}
                <b style={{ color: 'var(--text)' }}>
                  {fmtInt(selectedStats.hands)} {tr('рук', 'hands')}
                </b>
                {selectedStats.effCombos > 0
                  ? ` · ${fmtNum(selectedStats.effCombos, 1)} ${tr('комб', 'c')} (${fmtNum(selectedStats.rangePct, 1)}%)`
                  : ''}
              </span>
              <span className="matrix-hover-ev">
                {tr('ср. EV', 'avg EV')}{' '}
                <b
                  style={{
                    color:
                      selectedStats.evMean == null
                        ? 'var(--faint)'
                        : selectedStats.evMean >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtSignedBb(selectedStats.evMean)}
                </b>
              </span>
            </>
          ) : displayMode === 'pct' ? (
            <div className="matrix-scale">
              <span>{tr('Присутствие (6/4/12):', 'Presence (6/4/12):')}</span>
              <span>0%</span>
              <span className="matrix-scale-bar" aria-hidden="true" />
              <span>
                100%
                {computed.anchorLabel ? ` (${computed.anchorLabel})` : ''}
              </span>
              <span className="faint" style={{ marginLeft: 'auto' }}>
                {tr('Shift / тяните — область · Ctrl — добавить', 'Shift / drag — box · Ctrl — add')}
              </span>
            </div>
          ) : displayMode === 'hands' ? (
            <div className="matrix-scale">
              <span>{tr('Семплы (рук):', 'Samples (hands):')}</span>
              <span>0</span>
              <span className="matrix-scale-bar" aria-hidden="true" />
              <span>
                {fmtInt(computed.maxRawCount)}
                {computed.rawAnchorLabel ? ` (${computed.rawAnchorLabel})` : ''}
              </span>
              <span className="faint" style={{ marginLeft: 'auto' }}>
                {tr('Shift / тяните — область · Ctrl — добавить', 'Shift / drag — box · Ctrl — add')}
              </span>
            </div>
          ) : (
            <div className="matrix-scale">
              <span>{tr('EV от решения:', 'Decision EV:')}</span>
              <span className="neg-val">−</span>
              <span className="matrix-scale-bar ev" aria-hidden="true" />
              <span className="pos-val">+</span>
              <span className="faint" style={{ marginLeft: 'auto' }}>
                {tr('Shift / тяните — область · Ctrl — добавить', 'Shift / drag — box · Ctrl — add')}
              </span>
            </div>
          )}
        </div>
      </div>
    </div>
  );
};
