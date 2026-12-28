import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  ChevronDown,
  Copy,
  Download,
  ExternalLink,
  FileSpreadsheet,
  FolderInput,
  LayoutGrid,
  Lock,
  Minus,
  MoreHorizontal,
  Pencil,
  Plus,
  RotateCcw,
  Search,
  Settings,
  Sparkles,
  Store,
  Trash2,
  Upload,
  X,
  ZoomIn,
} from 'lucide-react';
import { api, ApiError } from '../api/client';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../config/edition';
import type {
  BulochkaStatusDto,
  EvaluatedCellDto,
  FilterSpec,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  OpenHandFn,
  PopupCellLayout,
  PopupConflictPolicy,
  PopupDetailDto,
  PopupPageLayout,
  PopupSummaryDto,
  PopupTabsPlacement,
  RawPopupResponse,
  StatCatalogItem,
  StudySetMode,
  SubjectSpec,
} from '../api/types';
import { AnchoredPopover } from '../components/AnchoredPopover';
import { Modal } from '../components/Modal';
import { CellInspectorDrawer } from '../components/popups/CellInspectorDrawer';
import { detachPopupToWindow } from '../components/popups/DetachedPopupWindow';
import { H2nImportModal } from '../components/popups/H2nImportModal';
import {
  PopupCatalogModal,
  type PopupCatalogModalMode,
} from '../components/popups/PopupCatalogModal';
import { PopupConflictModal } from '../components/popups/PopupConflictModal';
import { PopupEditor, type PopupTemplateKind } from '../components/popups/PopupEditor';
import { useI18n } from '../i18n';
import { StatBuilderView } from './StatBuilderView';
import { cleanText, fmtInt, fmtSignedBb } from '../utils/format';
import { buildBulochkaPackFilename } from '../utils/packFilename';
import { registerEscapeHandler } from '../utils/escapeStack';
import { getUiPref, setUiPref, subscribeUiPrefs } from '../utils/uiPrefs';

interface PopupsViewProps {
  visible?: boolean;
  detachedMode?: boolean;
  initialPopupId?: number | null;
  initialPageId?: string | null;
  initialZoom?: ZoomMode | null;
  activeDbPath?: string | null;
  onDetachPopup?: (ctx: { popupId: number; pageId: string | null; zoom: ZoomMode }) => void;
  dbLoaded?: boolean;
  subjectReady?: boolean;
  dbKey: string;
  totalHands?: number;
  popupsRev?: number;
  sizingRev?: number;
  subjectsRev?: number;
  pendingSelectPopupId?: number | null;
  onConsumedSelectPopupId?: () => void;
  subject: SubjectSpec;
  filter: FilterSpec | null;
  catalog: StatCatalogItem[];
  numericFields: string[];
  h2nConfigPath: string;
  onChangeH2nConfigPath?: (next: string) => void;
  bulochkaStatus?: BulochkaStatusDto | null;
  subjectLabel?: string;
  onSendHandsToVychitka?: (handUids: number[], spotLabel: string) => void;
  onOpenExport?: (preset: import('../api/types').ExportModalPreset) => void;
  onOpenStudySet?: (setId: string, mode: StudySetMode) => void;
  onCatalogChanged?: () => void;
  onSizingChanged?: () => void;
  onOpenSettings?: () => void;
  onOpenDatabase?: () => void;
  onOpenHand: OpenHandFn;
  starredMap?: Map<number, HandBookmarkDto>;
  starredFolders?: HandBookmarkFolderDto[];
  onToggleStar?: (handUid: number, targetPlayerId?: number | null) => Promise<void> | void;
  onAssignStarFolder?: (
    handUid: number,
    folderId: number | null,
    targetPlayerId?: number | null
  ) => Promise<void> | void;
  onActivePopupChanged?: (popupId: number | null) => void;
  onActivePageChanged?: (pageId: string | null) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export type ZoomMode = 'fit' | 'fit-width' | number;

const SHOW_SAMPLES_KEY = 'h2n5:popup-show-samples';
const POPUP_DECIMALS_KEY = 'h2n5:popup-decimals';
export const POPUP_DECIMALS_EVENT = 'h2n5:popup-decimals-changed';
const ZOOM_MODE_KEY = 'h2n5:popup-zoom-mode';
const DETACHED_ZOOM_MODE_KEY = 'h2n5:detached-popup-zoom-mode';
const INSPECTOR_WIDE_KEY = 'h2n5:inspector-wide';
const LAST_POPUP_ID_KEY = 'h2n5:last-popup-id';
const LAST_POPUP_PAGES_KEY = 'h2n5:last-popup-pages';

export type PopupDecimals = 0 | 1;

function normalizePopupDecimals(raw: unknown): PopupDecimals {
  return raw === 0 || raw === '0' ? 0 : 1;
}

export function readStoredPopupDecimals(): PopupDecimals {
  const pref = getUiPref<unknown>('popup_decimals', null);
  if (pref !== null) return normalizePopupDecimals(pref);
  try {
    const raw = window.localStorage.getItem(POPUP_DECIMALS_KEY);
    if (raw != null) return normalizePopupDecimals(raw);
  } catch {
    // ignore
  }
  return 1;
}

export function writeStoredPopupDecimals(decimals: PopupDecimals): void {
  const next: PopupDecimals = decimals === 0 ? 0 : 1;
  setUiPref('popup_decimals', next);
  try {
    window.localStorage.setItem(POPUP_DECIMALS_KEY, String(next));
  } catch {
    // ignore
  }
  window.dispatchEvent(new CustomEvent(POPUP_DECIMALS_EVENT, { detail: next }));
}

function normalizeZoomMode(raw: unknown): ZoomMode {
  if (raw === 'fit' || raw === 'auto' || raw == null || raw === '') return 'fit';
  if (raw === 'fit-width') return 'fit-width';
  const n = Number(raw);
  if (Number.isFinite(n) && n >= 0.5 && n <= 1.4) {
    return Math.round(n * 100) / 100;
  }
  return 'fit';
}

function readStoredZoomMode(): ZoomMode {
  const pref = getUiPref<unknown>('popup_zoom_mode', null);
  if (pref !== null) return normalizeZoomMode(pref);
  try {
    const raw = window.localStorage.getItem(ZOOM_MODE_KEY);
    if (raw) return normalizeZoomMode(raw);
  } catch {
    // ignore
  }
  return 'fit';
}

function writeStoredZoomMode(mode: ZoomMode): void {
  setUiPref('popup_zoom_mode', mode);
  try {
    window.localStorage.setItem(ZOOM_MODE_KEY, String(mode));
  } catch {
    // ignore
  }
}

function readStoredDetachedZoomMode(): ZoomMode | null {
  const pref = getUiPref<unknown>('detached_popup_zoom_mode', null);
  if (pref !== null) return normalizeZoomMode(pref);
  try {
    const raw = window.localStorage.getItem(DETACHED_ZOOM_MODE_KEY);
    if (raw) return normalizeZoomMode(raw);
  } catch {
    // ignore
  }
  return null;
}

function writeStoredDetachedZoomMode(mode: ZoomMode): void {
  setUiPref('detached_popup_zoom_mode', mode);
  try {
    window.localStorage.setItem(DETACHED_ZOOM_MODE_KEY, String(mode));
  } catch {
    // ignore
  }
}

function readLastPopupId(): number | null {
  const pref = getUiPref<unknown>('popup_last_id', null);
  if (pref !== null) {
    const n = Number(pref);
    return Number.isFinite(n) && n > 0 ? n : null;
  }
  try {
    const raw = window.localStorage.getItem(LAST_POPUP_ID_KEY);
    if (!raw) return null;
    const n = Number(raw);
    return Number.isFinite(n) && n > 0 ? n : null;
  } catch {
    return null;
  }
}

function writeLastPopupId(id: number): void {
  setUiPref('popup_last_id', id);
  try {
    window.localStorage.setItem(LAST_POPUP_ID_KEY, String(id));
  } catch {
    // ignore
  }
}

function readLastPageForPopup(popupId: number): string | null {
  const prefMap = getUiPref<Record<string, string> | null>('popup_last_pages', null);
  if (prefMap && typeof prefMap[String(popupId)] === 'string') {
    return prefMap[String(popupId)];
  }
  try {
    const raw = window.localStorage.getItem(LAST_POPUP_PAGES_KEY);
    if (!raw) return null;
    const map = JSON.parse(raw) as Record<string, string>;
    return typeof map[String(popupId)] === 'string' ? map[String(popupId)] : null;
  } catch {
    return null;
  }
}

function writeLastPageForPopup(popupId: number, pageId: string): void {
  const existing = getUiPref<Record<string, string>>('popup_last_pages', {});
  const nextMap: Record<string, string> = { ...(existing && typeof existing === 'object' ? existing : {}), [String(popupId)]: pageId };
  setUiPref('popup_last_pages', nextMap);
  try {
    window.localStorage.setItem(LAST_POPUP_PAGES_KEY, JSON.stringify(nextMap));
  } catch {
    // ignore
  }
}

function formatStatDisplay(raw: string | null | undefined, decimals: PopupDecimals = 1): string {
  if (!raw) return '--';
  // Real Hand2Note convention: NEVER waste popup cell width on trailing `%`!
  const trimmed = raw.trim().replace(/%$/, '');
  if (/^-?\d{4,}$/.test(trimmed)) {
    return fmtInt(Number(trimmed));
  }
  if (decimals === 0) {
    const decMatch = trimmed.match(/^([+\-−])?(\d+\.\d+)$/);
    if (decMatch) {
      const signPrefix = decMatch[1] ?? '';
      const num = Number(`${signPrefix === '−' ? '-' : signPrefix}${decMatch[2]}`);
      if (Number.isFinite(num)) {
        const rawRounded = num < 0 ? -Math.round(Math.abs(num)) : Math.round(num);
        const rounded = Object.is(rawRounded, -0) ? 0 : rawRounded;
        if (rounded === 0) return '0';
        const absStr = Math.abs(rounded) >= 1000 ? fmtInt(Math.abs(rounded)) : String(Math.abs(rounded));
        if (rounded < 0) return `−${absStr}`;
        return signPrefix === '+' ? `+${absStr}` : absStr;
      }
    }
  }
  return trimmed;
}

function compactSample(value: number): string {
  if (value < 1000) return String(value);
  if (value < 10000) return `${(value / 1000).toFixed(1)}k`;
  return `${Math.round(value / 1000)}k`;
}

function displayPopupName(name?: string | null, fallback = 'Popup'): string {
  const cleaned = cleanText(name);
  if (!cleaned) return fallback;
  return cleaned.replace(/\b(PokerDesk|Hand2Note 5)\b/g, 'Bulochka-h5');
}

interface PageTreeNode {
  key: string;
  label: string;
  depth: number;
  page: PopupPageLayout | null;
  children: PageTreeNode[];
  leafCount: number;
}

function splitPageSegments(pg: PopupPageLayout): string[] {
  const raw = cleanText(pg.path) || cleanText(pg.title) || pg.id;
  const parts = raw
    .split(' / ')
    .map((s) => s.trim())
    .filter(Boolean);
  return parts.length > 0 ? parts : [cleanText(pg.title) || pg.id];
}

function formatPageBreadcrumb(pg: PopupPageLayout): string {
  return splitPageSegments(pg).join(' › ');
}

function buildPageTree(pages: PopupPageLayout[]): {
  roots: PageTreeNode[];
  isHierarchical: boolean;
} {
  const roots: PageTreeNode[] = [];
  let isHierarchical = false;

  for (const pg of pages) {
    const segs = splitPageSegments(pg);
    if (segs.length > 1) isHierarchical = true;

    let siblings = roots;
    let prefix = '';
    for (let i = 0; i < segs.length; i++) {
      const seg = segs[i];
      const nodeKey = prefix ? `${prefix} / ${seg}` : seg;
      const isLast = i === segs.length - 1;
      let existing = siblings.find((n) => n.key === nodeKey);

      if (existing && isLast && (existing.page != null || existing.children.some((c) => c.key.startsWith(`${nodeKey}#`)))) {
        // Multiple tables inside the exact same H2N3 tab (e.g. TA_2026 in MVP 4.0):
        // group cleanly as numbered sub-tabs (`1`, `2`, `3`...) under one tab node
        if (existing.page != null) {
          const firstPg = existing.page;
          existing.page = null;
          existing.children.unshift({
            key: `${nodeKey}#1`,
            label: '1',
            depth: i + 1,
            page: firstPg,
            children: [],
            leafCount: 1,
          });
        }
        const nextIdx = existing.children.length + 1;
        existing.children.push({
          key: `${nodeKey}#${nextIdx}`,
          label: String(nextIdx),
          depth: i + 1,
          page: pg,
          children: [],
          leafCount: 1,
        });
        isHierarchical = true;
        break;
      }

      if (!existing) {
        existing = {
          key: nodeKey,
          label: seg,
          depth: i,
          page: isLast ? pg : null,
          children: [],
          leafCount: 0,
        };
        siblings.push(existing);
      } else if (isLast) {
        existing.page = pg;
      }

      siblings = existing.children;
      prefix = nodeKey;
    }
  }

  const countLeaves = (node: PageTreeNode): number => {
    let n = node.page ? 1 : 0;
    for (const ch of node.children) {
      n += countLeaves(ch);
    }
    node.leafCount = n;
    return n;
  };
  for (const r of roots) countLeaves(r);

  return { roots, isHierarchical };
}

function firstLeafPage(node: PageTreeNode): PopupPageLayout | null {
  if (node.page) return node.page;
  for (const ch of node.children) {
    const found = firstLeafPage(ch);
    if (found) return found;
  }
  return null;
}

function subtreeContainsPage(node: PageTreeNode, pageId: string): boolean {
  if (node.page?.id === pageId) return true;
  return node.children.some((ch) => subtreeContainsPage(ch, pageId));
}

function findActiveNodeChain(nodes: PageTreeNode[], targetPageId: string): PageTreeNode[] {
  for (const node of nodes) {
    if (node.page?.id === targetPageId) {
      return [node];
    }
    if (node.children.length > 0) {
      const sub = findActiveNodeChain(node.children, targetPageId);
      if (sub.length > 0) {
        return [node, ...sub];
      }
    }
  }
  return [];
}

function isStatLikeCell(cell: PopupCellLayout): boolean {
  return (
    cell.kind === 'stat' ||
    cell.kind === 'derived' ||
    cell.kind === 'hands_counter' ||
    cell.kind === 'system'
  );
}

function isNonEmptyCell(cell: PopupCellLayout): boolean {
  if (isStatLikeCell(cell)) return true;
  if (
    cell.kind === 'badge' ||
    cell.kind === 'diagram_preflop' ||
    cell.kind === 'diagram_postflop' ||
    cell.kind === 'notes'
  ) {
    return true;
  }
  return cleanText(cell.text ?? cell.label).length > 0;
}

/** Human-readable title for clicked H2N3 cell using surrounding row/col labels + token decoding. */
function humanizeClickedCellTitle(
  page: PopupPageLayout,
  cell: PopupCellLayout,
  statId: string,
  lang: 'ru' | 'en' = 'ru'
): string {
  const targetPanel = cell.panel_idx ?? 0;
  // 1. Find nearest left text label on the same row within the same panel
  let rowLabel = '';
  let bestColDist = Infinity;
  for (const c of page.cells) {
    if ((c.panel_idx ?? 0) !== targetPanel) continue;
    if (isStatLikeCell(c)) continue;
    const txt = cleanText(c.text ?? c.label);
    if (!txt) continue;
    const rStart = c.row;
    const rEnd = c.row + Math.max(1, c.row_span || 1);
    if (cell.row >= rStart && cell.row < rEnd && c.col < cell.col) {
      const dist = cell.col - (c.col + Math.max(1, c.col_span || 1) - 1);
      if (dist >= 0 && dist < bestColDist && dist <= 12) {
        bestColDist = dist;
        rowLabel = txt;
      }
    }
  }

  // 2. Find nearest text header above in the same column within the same panel
  let colHeader = '';
  let bestRowDist = Infinity;
  for (const c of page.cells) {
    if ((c.panel_idx ?? 0) !== targetPanel) continue;
    if (isStatLikeCell(c)) continue;
    const txt = cleanText(c.text ?? c.label);
    if (!txt) continue;
    const cStart = c.col;
    const cEnd = c.col + Math.max(1, c.col_span || 1);
    if (cell.col >= cStart && cell.col < cEnd && c.row < cell.row) {
      const dist = cell.row - (c.row + Math.max(1, c.row_span || 1) - 1);
      if (dist >= 0 && dist < bestRowDist && dist <= 12) {
        bestRowDist = dist;
        colHeader = txt;
      }
    }
  }

  const expandStreet = (s: string) => {
    const u = s.trim().toUpperCase();
    if (u === 'F') return lang === 'en' ? 'Flop' : 'Флоп';
    if (u === 'T') return lang === 'en' ? 'Turn' : 'Тёрн';
    if (u === 'R') return lang === 'en' ? 'River' : 'Ривер';
    return s.trim();
  };

  const parts: string[] = [];
  if (rowLabel) parts.push(rowLabel);
  if (colHeader && colHeader.toLowerCase() !== rowLabel.toLowerCase()) {
    parts.push(expandStreet(colHeader));
  }
  if (parts.length > 0) {
    const pageTitle = cleanText(page.title);
    if (pageTitle && parts.length === 1) {
      parts.push(pageTitle);
    }
    return parts.join(' · ');
  }

  // 3. Fallback: decode raw H2N3 identifier like `pu_SRP_CB_F_Total_bb0+`
  const raw = cleanText(cell.label) || statId;
  if (!raw.includes('_')) return raw;
  const tokens = raw
    .replace(/^(?:pu|hud|h2n_[fe])_/i, '')
    .split('_')
    .filter(Boolean)
    .map((tok) => {
      const u = tok.toUpperCase();
      if (u === 'CB' || u === 'CBET') return lang === 'en' ? 'CBet' : 'Контбет';
      if (u === 'SRP') return 'SRP';
      if (u === '3BP') return lang === 'en' ? '3Bet Pot' : '3-бет пот';
      if (u === '4BP') return lang === 'en' ? '4Bet Pot' : '4-бет пот';
      if (u === 'F') return lang === 'en' ? 'Flop' : 'Флоп';
      if (u === 'T') return lang === 'en' ? 'Turn' : 'Тёрн';
      if (u === 'R') return lang === 'en' ? 'River' : 'Ривер';
      if (u === 'TOTAL' || u === 'TOT') return lang === 'en' ? 'Total' : 'Всего';
      if (/^BB0\+$/i.test(tok)) return 'bb ≥ 0';
      if (/^BB(\d+)\+$/i.test(tok)) return tok.replace(/^bb(\d+)\+$/i, 'bb ≥ $1');
      return tok;
    });
  return tokens.join(' · ') || raw;
}

function resolveColorRange(cell: PopupCellLayout, evaluated?: EvaluatedCellDto): string | undefined {
  if (evaluated?.color) return evaluated.color;
  const val = evaluated?.value;
  const ranges = cell.style?.color_ranges;
  if (val == null || !ranges || ranges.length === 0) return cell.style?.fg ?? undefined;
  for (const r of ranges) {
    const loOk = r.from == null || val >= r.from;
    const hiOk = r.to == null || val <= r.to;
    if (loOk && hiOk) {
      return r.fg || r.color || cell.style?.fg || undefined;
    }
  }
  return cell.style?.fg ?? undefined;
}

/** Per-side native CSS border properties (`box-sizing: border-box` never shifts grid tracks and avoids Skia inset-shadow subpixel bleed under fractional scale/DPI). */
function cellBorderStyles(
  sides?: string | null,
  color?: string | null,
  width?: number | null
): Pick<React.CSSProperties, 'borderTop' | 'borderRight' | 'borderBottom' | 'borderLeft'> {
  if (!sides) return {};
  const baseCol = color || 'rgba(255, 255, 255, 0.14)';
  const rawW = width ?? 1;
  // Render H2N3 0.5px hairlines cleanly as crisp translucent 1px lines instead of thick opaque bars
  const isHairline = rawW > 0 && rawW < 0.75;
  const col = isHairline ? `color-mix(in srgb, ${baseCol} 55%, transparent)` : baseCol;
  const w = isHairline ? 1 : Math.max(1, Math.min(2, Math.round(rawW)));
  const decl = `${w}px solid ${col}`;
  const out: Pick<React.CSSProperties, 'borderTop' | 'borderRight' | 'borderBottom' | 'borderLeft'> = {};
  if (sides.includes('t')) out.borderTop = decl;
  if (sides.includes('r')) out.borderRight = decl;
  if (sides.includes('b')) out.borderBottom = decl;
  if (sides.includes('l')) out.borderLeft = decl;
  return out;
}

/** Detect ultra-tight H2N3 WPF padding (e.g. MVP POPUP 4.0 `0.1, 0, 1.1, 0`) vs standard padding (`4, 2, 4, 2`). */
function isDenseH2nPadding(pad?: [number, number, number, number] | null): boolean {
  if (!pad || pad.length < 4) return false;
  const padV = (pad[0] || 0) + (pad[2] || 0);
  const padH = (pad[1] || 0) + (pad[3] || 0);
  return padV <= 1.0 && padH <= 3.0;
}

/** Resolve the exact CSS font-size (px) used for rendering a popup cell. */
function resolveCellFontSize(cell: PopupCellLayout, statLike: boolean, isH2nNative = false): number {
  if (cell.style?.font_size != null) {
    if (isH2nNative) {
      // H2N3 dense-padding sheets (e.g. MVP POPUP 4.0 with 0px vertical padding and 14/18 WPF DIP fonts)
      // pack 50+ rows into ~780px; scaling WPF DIP by 0.84 preserves sharp 11.8–15px density
      // matching H2N3's real canvas proportions without changing standard-padding sheets (12px).
      if (isDenseH2nPadding(cell.style.padding) && cell.style.font_size >= 13) {
        return Math.max(10.5, Math.min(15, Math.round(cell.style.font_size * 0.84 * 10) / 10));
      }
      return Math.max(10.5, Math.min(16, cell.style.font_size));
    }
    return statLike
      ? Math.max(11.5, Math.min(14, cell.style.font_size + 1))
      : Math.max(10.5, Math.min(13.5, cell.style.font_size + 0.5));
  }
  return statLike ? 12 : 11.5;
}

let popupMeasureCtx: CanvasRenderingContext2D | null | undefined;
const popupTextWidthCache = new Map<string, number>();

/** Exact pixel width of a popup cell label at its actual rendered font-size & weight. */
function measurePopupTextPx(text: string, fontSize: number, bold: boolean): number {
  if (!text) return 0;
  const key = `${bold ? 1 : 0}|${fontSize}|${text}`;
  const cached = popupTextWidthCache.get(key);
  if (cached !== undefined) return cached;
  if (popupMeasureCtx === undefined && typeof document !== 'undefined') {
    try {
      const c = document.createElement('canvas');
      popupMeasureCtx = c.getContext('2d');
    } catch {
      popupMeasureCtx = null;
    }
  }
  let width: number;
  if (popupMeasureCtx) {
    popupMeasureCtx.font = `${bold ? 750 : 560} ${fontSize}px Inter, "Segoe UI", system-ui, sans-serif`;
    width = Math.ceil(popupMeasureCtx.measureText(text).width * 1.05);
  } else {
    width = Math.ceil(text.length * fontSize * (bold ? 0.64 : 0.58));
  }
  if (popupTextWidthCache.size > 4000) popupTextWidthCache.clear();
  popupTextWidthCache.set(key, width);
  return width;
}

/**
 * Compute tight, deterministic H2N3 pixel tracks strictly from the STATIC popup layout
 * (NEVER from evaluated cell digit lengths — switching Pool <-> Player must NEVER shift
 * column widths or auto-zoom!).
 */
function computeCompactGrid(
  cells: PopupCellLayout[],
  rowsHint: number,
  colsHint: number,
  background: string | null | undefined,
  layout: PopupPageLayout['layout'] | undefined,
  showSamples: boolean,
  isH2nNative: boolean
) {
  if (cells.length === 0) {
    return {
      minRow: 0,
      minCol: 0,
      rows: 1,
      cols: 1,
      colWidths: [100],
      rowHeights: [24],
      naturalWidth: 102,
      naturalHeight: 26,
      colTracks: '100px',
      rowTracks: '24px',
      panelIsDense: false,
    };
  }

  const pageBgNorm = (background || '').trim().toLowerCase();
  const hasDistinctBg = (c: PopupCellLayout): boolean => {
    const bg = (c.style?.bg || '').trim().toLowerCase();
    return bg.length > 0 && bg !== pageBgNorm;
  };

  let minRow = Infinity;
  let minCol = Infinity;
  let maxRow = 0;
  let maxCol = 0;
  let occupiedCount = 0;
  let densePadCount = 0;

  for (const c of cells) {
    // Keep content cells, border-carrying perimeter cells, and (for H2N3) painted block cells
    // while ignoring empty unbordered canvas-filler cells outside all tables.
    if (!isNonEmptyCell(c) && !c.style?.border_sides && !(isH2nNative && hasDistinctBg(c))) continue;
    if (isNonEmptyCell(c)) {
      occupiedCount += 1;
      if (isDenseH2nPadding(c.style?.padding)) densePadCount += 1;
    }
    if (c.row < minRow) minRow = c.row;
    if (c.col < minCol) minCol = c.col;
    const er = c.row + Math.max(1, c.row_span || 1);
    const ec = c.col + Math.max(1, c.col_span || 1);
    if (er > maxRow) maxRow = er;
    if (ec > maxCol) maxCol = ec;
  }

  const panelIsDense = isH2nNative && densePadCount > 0 && densePadCount * 2 >= occupiedCount;

  if (!Number.isFinite(minRow) || !Number.isFinite(minCol)) {
    minRow = 0;
    minCol = 0;
    maxRow = Math.max(1, rowsHint || 1);
    maxCol = Math.max(1, colsHint || 1);
  }

  const rows = Math.max(1, maxRow - minRow);
  const cols = Math.max(1, maxCol - minCol);

  let colWidths: number[];
  if (
    layout?.col_widths &&
    layout.col_widths.length === cols &&
    layout.col_widths.every((w) => typeof w === 'number' && w > 0)
  ) {
    colWidths = layout.col_widths.map((w) => Math.round(Math.max(10, Math.min(260, w))));
  } else {
    const colHasStat = new Array<boolean>(cols).fill(false);
    const colHasWideStat = new Array<boolean>(cols).fill(false);
    const colHasSingleContent = new Array<boolean>(cols).fill(false);
    const colCoveredBySpan = new Array<boolean>(cols).fill(false);
    const colHasBorder = new Array<boolean>(cols).fill(false);
    const colHasVertBorder = new Array<boolean>(cols).fill(false);
    const colHasBg = new Array<boolean>(cols).fill(false);
    const colMaxTextPx = new Array<number>(cols).fill(0);
    const colMaxFontSize = new Array<number>(cols).fill(11.5);

    for (const c of cells) {
      const ci = c.col - minCol;
      const span = Math.max(1, c.col_span || 1);
      if (ci < 0 || ci >= cols) continue;
      const bs = c.style?.border_sides || '';
      const distinctBg = isH2nNative && hasDistinctBg(c);
      if (bs) {
        const hasV = bs.includes('l') || bs.includes('r');
        for (let k = ci; k < Math.min(cols, ci + span); k++) {
          colHasBorder[k] = true;
          if (hasV) colHasVertBorder[k] = true;
        }
      }
      if (distinctBg) {
        for (let k = ci; k < Math.min(cols, ci + span); k++) {
          colHasBg[k] = true;
        }
      }

      if (!isNonEmptyCell(c)) continue;
      const statLike = isStatLikeCell(c);
      const fs = resolveCellFontSize(c, statLike, isH2nNative);

      if (span === 1) {
        colHasSingleContent[ci] = true;
        if (fs > colMaxFontSize[ci]) colMaxFontSize[ci] = fs;
        if (statLike) {
          colHasStat[ci] = true;
          const lbl = cleanText(c.label);
          if (
            c.kind === 'hands_counter' ||
            /hands|dist|d0\d|d1\d|barr/i.test(`${lbl} ${c.stat_id ?? ''}`)
          ) {
            colHasWideStat[ci] = true;
          }
        } else {
          const txt = cleanText(c.text ?? c.label);
          if (txt) {
            const isBold = Boolean(c.style?.bold || (!isH2nNative && c.row === minRow));
            const px = measurePopupTextPx(txt, fs, isBold);
            const capPx = c.kind === 'badge' ? Math.min(68, px) : px;
            if (capPx > colMaxTextPx[ci]) colMaxTextPx[ci] = capPx;
          }
        }
      } else {
        for (let k = ci; k < Math.min(cols, ci + span); k++) {
          colCoveredBySpan[k] = true;
          if (fs > colMaxFontSize[k]) colMaxFontSize[k] = fs;
        }
      }
    }

    const colActive = colHasSingleContent.map(
      (single, i) => single || colCoveredBySpan[i] || colHasBorder[i] || colHasBg[i]
    );
    const hasBefore = new Array<boolean>(cols).fill(false);
    const hasAfter = new Array<boolean>(cols).fill(false);
    for (let i = 0; i < cols; i++) {
      hasBefore[i] = colActive[i] || (i > 0 && hasBefore[i - 1]);
    }
    for (let i = cols - 1; i >= 0; i--) {
      hasAfter[i] = colActive[i] || (i < cols - 1 && hasAfter[i + 1]);
    }

    colWidths = new Array<number>(cols).fill(0);
    let pureGapRun = 0;
    for (let i = 0; i < cols; i++) {
      if (colHasStat[i]) {
        pureGapRun = 0;
        if (panelIsDense) {
          const fontBoost = colMaxFontSize[i] > 12.5 ? Math.ceil((colMaxFontSize[i] - 12.5) * 3) : 0;
          const headerW = colMaxTextPx[i] > 0 ? Math.min(130, colMaxTextPx[i] + 6) : 0;
          const baseW =
            (colHasWideStat[i]
              ? showSamples
                ? 64
                : 46
              : showSamples
                ? 56
                : 37) + fontBoost;
          colWidths[i] = Math.max(35, baseW, headerW);
        } else {
          const fontBoost = colMaxFontSize[i] > 12 ? Math.ceil((colMaxFontSize[i] - 12) * 4) : 0;
          const headerW =
            colMaxTextPx[i] > 0 ? Math.min(155, colMaxTextPx[i] + (isH2nNative ? 12 : 16)) : 0;
          const baseW =
            (colHasWideStat[i]
              ? showSamples
                ? 78
                : 56
              : showSamples
                ? 70
                : isH2nNative
                  ? 48
                  : 54) + fontBoost;
          colWidths[i] = Math.max(isH2nNative ? 44 : 50, baseW, headerW);
        }
      } else if (colHasSingleContent[i]) {
        pureGapRun = 0;
        // Tight width for 1-3 char glyphs/units (`%`, `│`, `―`, `F`, `C`, `R`), full fit for labels
        const isShortGlyph = colMaxTextPx[i] <= 20;
        const pad = panelIsDense ? (isShortGlyph ? 6 : 10) : isShortGlyph ? 10 : isH2nNative ? 16 : 24;
        const minW = panelIsDense
          ? isShortGlyph
            ? 16
            : 26
          : isH2nNative
            ? isShortGlyph
              ? 18
              : 30
            : 54;
        colWidths[i] = Math.max(minW, Math.min(420, colMaxTextPx[i] + pad));
      } else if (colCoveredBySpan[i]) {
        pureGapRun = 0;
        colWidths[i] = panelIsDense ? 22 : isH2nNative ? 28 : 46;
      } else if (colHasBorder[i]) {
        pureGapRun = 0;
        // Empty perimeter/padding column inside a bordered box — NEVER collapse to 0px!
        colWidths[i] = panelIsDense ? (colHasVertBorder[i] ? 10 : 8) : colHasVertBorder[i] ? 14 : 12;
      } else if (colHasBg[i]) {
        pureGapRun = 0;
        colWidths[i] = panelIsDense ? 8 : 12;
      } else {
        const occBefore = i > 0 && hasBefore[i - 1];
        const occAfter = i < cols - 1 && hasAfter[i + 1];
        if (occBefore && occAfter) {
          pureGapRun += 1;
          colWidths[i] = panelIsDense
            ? pureGapRun <= 3
              ? 8
              : 0
            : isH2nNative
              ? pureGapRun <= 3
                ? 12
                : 0
              : pureGapRun === 1
                ? 11
                : 0;
        } else {
          pureGapRun = 0;
          colWidths[i] = 0;
        }
      }
    }

    for (const c of cells) {
      const span = Math.max(1, c.col_span || 1);
      // NEVER measure internal filter names (`c.label`) on multi-col stat cells (e.g. `SQZ NAI vs CO+BTN [BB]`):
      // stat cells only render a compact number like `14.2`, not their internal filter description!
      if (span <= 1 || !isNonEmptyCell(c) || isStatLikeCell(c)) continue;
      const ci = c.col - minCol;
      if (ci < 0 || ci >= cols) continue;
      const end = Math.min(cols, ci + span);
      const txt = cleanText(c.text ?? c.label);
      if (!txt) continue;
      const fs = resolveCellFontSize(c, isStatLikeCell(c), isH2nNative);
      const isBold = Boolean(c.style?.bold || !isH2nNative);
      const needed = Math.min(340, measurePopupTextPx(txt, fs, isBold) + (panelIsDense ? 8 : isH2nNative ? 14 : 18));
      let currentSum = 0;
      const activeCols: number[] = [];
      for (let k = ci; k < end; k++) {
        currentSum += colWidths[k];
        if (colWidths[k] > 0) activeCols.push(k);
      }
      if (needed > currentSum && activeCols.length > 0) {
        const extra = Math.ceil((needed - currentSum) / activeCols.length);
        for (const k of activeCols) {
          colWidths[k] += extra;
        }
      }
    }
  }

  let rowHeights: number[];
  if (
    layout?.row_heights &&
    layout.row_heights.length === rows &&
    layout.row_heights.every((h) => typeof h === 'number' && h > 0)
  ) {
    rowHeights = layout.row_heights.map((h) => Math.round(Math.max(8, Math.min(44, h))));
  } else {
    const rowOccupied = new Array<boolean>(rows).fill(false);
    const rowIsHeader = new Array<boolean>(rows).fill(false);
    const rowHasBorder = new Array<boolean>(rows).fill(false);
    const rowHasHorizBorder = new Array<boolean>(rows).fill(false);
    const rowHasBg = new Array<boolean>(rows).fill(false);
    const rowMaxFontSize = new Array<number>(rows).fill(11.5);
    for (const c of cells) {
      const ri = c.row - minRow;
      const rSpan = Math.max(1, c.row_span || 1);
      if (ri < 0 || ri >= rows) continue;
      const bs = c.style?.border_sides || '';
      const distinctBg = isH2nNative && hasDistinctBg(c);
      if (bs) {
        const hasH = bs.includes('t') || bs.includes('b');
        for (let k = ri; k < Math.min(rows, ri + rSpan); k++) {
          rowHasBorder[k] = true;
          if (hasH) rowHasHorizBorder[k] = true;
        }
      }
      if (distinctBg) {
        for (let k = ri; k < Math.min(rows, ri + rSpan); k++) {
          rowHasBg[k] = true;
        }
      }
      if (!isNonEmptyCell(c)) continue;
      const fs = resolveCellFontSize(c, isStatLikeCell(c), isH2nNative);
      for (let k = ri; k < Math.min(rows, ri + rSpan); k++) {
        rowOccupied[k] = true;
        if (fs > rowMaxFontSize[k]) rowMaxFontSize[k] = fs;
      }
      if (!isStatLikeCell(c) && (c.style?.bold || (c.col_span ?? 1) > 1 || ri === 0)) {
        rowIsHeader[ri] = true;
      }
    }

    const rowActive = rowOccupied.map((occ, i) => occ || rowHasBorder[i] || rowHasBg[i]);
    const rBefore = new Array<boolean>(rows).fill(false);
    const rAfter = new Array<boolean>(rows).fill(false);
    for (let i = 0; i < rows; i++) rBefore[i] = rowActive[i] || (i > 0 && rBefore[i - 1]);
    for (let i = rows - 1; i >= 0; i--) rAfter[i] = rowActive[i] || (i < rows - 1 && rAfter[i + 1]);

    rowHeights = new Array<number>(rows).fill(0);
    let vertBorderSpacerRun = 0;
    let bgSpacerRun = 0;
    let pureGapRun = 0;
    for (let i = 0; i < rows; i++) {
      if (rowOccupied[i]) {
        vertBorderSpacerRun = 0;
        bgSpacerRun = 0;
        pureGapRun = 0;
        if (panelIsDense) {
          rowHeights[i] = Math.max(17, Math.ceil(rowMaxFontSize[i] * 1.38) + 1);
        } else if (isH2nNative) {
          const fontMinH = rowMaxFontSize[i] >= 13 ? Math.ceil(rowMaxFontSize[i] * 1.55) + 2 : 0;
          rowHeights[i] = Math.max(21, fontMinH);
        } else {
          const fontMinH = rowMaxFontSize[i] >= 13 ? Math.ceil(rowMaxFontSize[i] * 1.95) + 2 : 0;
          rowHeights[i] = Math.max(rowIsHeader[i] ? 26 : 25, fontMinH);
        }
      } else if (rowHasHorizBorder[i]) {
        vertBorderSpacerRun = 0;
        bgSpacerRun = 0;
        pureGapRun = 0;
        // Bottom/top box-edge padding row — NEVER collapse to 0px!
        rowHeights[i] = panelIsDense ? 9 : 12;
      } else if (rowHasBorder[i]) {
        vertBorderSpacerRun += 1;
        bgSpacerRun = 0;
        pureGapRun = 0;
        rowHeights[i] = vertBorderSpacerRun <= 2 ? (panelIsDense ? 7 : 10) : 0;
      } else if (rowHasBg[i]) {
        bgSpacerRun += 1;
        vertBorderSpacerRun = 0;
        pureGapRun = 0;
        rowHeights[i] = bgSpacerRun <= 2 ? (panelIsDense ? 7 : 10) : 0;
      } else {
        vertBorderSpacerRun = 0;
        bgSpacerRun = 0;
        const occBefore = i > 0 && rBefore[i - 1];
        const occAfter = i < rows - 1 && rAfter[i + 1];
        if (occBefore && occAfter) {
          pureGapRun += 1;
          rowHeights[i] = panelIsDense
            ? pureGapRun <= 2
              ? 7
              : 0
            : isH2nNative
              ? pureGapRun <= 2
                ? 11
                : 0
              : pureGapRun === 1
                ? 8
                : 0;
        } else {
          pureGapRun = 0;
          rowHeights[i] = 0;
        }
      }
    }
  }

  const naturalWidth = colWidths.reduce((s, w) => s + w, 0);
  const naturalHeight = rowHeights.reduce((s, h) => s + h, 0);

  return {
    minRow,
    minCol,
    rows,
    cols,
    colWidths,
    rowHeights,
    naturalWidth,
    naturalHeight,
    colTracks: colWidths.map((w) => `${w}px`).join(' '),
    rowTracks: rowHeights.map((h) => `${h}px`).join(' '),
    panelIsDense,
  };
}

type CompactGridMetrics = ReturnType<typeof computeCompactGrid>;

interface PlacedPopupPanel {
  panelIdx: number;
  x: number;
  y: number;
  grid: CompactGridMetrics;
  cells: PopupCellLayout[];
}

interface PageCanvasMetrics {
  isMulti: boolean;
  panels: PlacedPopupPanel[];
  naturalWidth: number;
  naturalHeight: number;
}

/**
 * Lay out either a single table or a multi-table H2N3 canvas (e.g. MVP POPUP 4.0 `TA_2026`
 * with PREFLOP/SRP on left, 3bet Pot/BVB on right, HUD links + badges bottom-right) with
 * guaranteed zero overlap while preserving original H2N3 relative 2D geometry.
 */
function computePageCanvas(
  page: PopupPageLayout,
  showSamples: boolean,
  isH2nNative: boolean
): PageCanvasMetrics {
  const metaPanels = page.panels && page.panels.length > 1 ? page.panels : null;
  if (!metaPanels) {
    const grid = computeCompactGrid(
      page.cells,
      page.rows,
      page.cols,
      page.background,
      page.layout,
      showSamples,
      isH2nNative
    );
    return {
      isMulti: false,
      panels: [{ panelIdx: 0, x: 0, y: 0, grid, cells: page.cells }],
      naturalWidth: grid.naturalWidth,
      naturalHeight: grid.naturalHeight,
    };
  }

  const byPanel = new Map<number, PopupCellLayout[]>();
  for (const c of page.cells) {
    const pid = c.panel_idx ?? 0;
    let list = byPanel.get(pid);
    if (!list) {
      list = [];
      byPanel.set(pid, list);
    }
    list.push(c);
  }

  const rawItems = metaPanels
    .map((m) => {
      const pCells = byPanel.get(m.panel_idx) ?? [];
      if (pCells.length === 0) return null;
      const grid = computeCompactGrid(
        pCells,
        m.rows,
        m.cols,
        page.background,
        undefined,
        showSamples,
        isH2nNative
      );
      return {
        panelIdx: m.panel_idx,
        origX: Number.isFinite(m.x) ? m.x : 0,
        origY: Number.isFinite(m.y) ? m.y : 0,
        grid,
        cells: pCells,
      };
    })
    .filter((x): x is NonNullable<typeof x> => x !== null);

  if (rawItems.length <= 1) {
    const first = rawItems[0];
    if (!first) {
      const grid = computeCompactGrid(page.cells, page.rows, page.cols, page.background, page.layout, showSamples, isH2nNative);
      return {
        isMulti: false,
        panels: [{ panelIdx: 0, x: 0, y: 0, grid, cells: page.cells }],
        naturalWidth: grid.naturalWidth,
        naturalHeight: grid.naturalHeight,
      };
    }
    return {
      isMulti: false,
      panels: [{ panelIdx: first.panelIdx, x: 0, y: 0, grid: first.grid, cells: first.cells }],
      naturalWidth: first.grid.naturalWidth,
      naturalHeight: first.grid.naturalHeight,
    };
  }

  const minX = Math.min(...rawItems.map((it) => it.origX));
  const minY = Math.min(...rawItems.map((it) => it.origY));
  const sorted = rawItems
    .map((it) => ({
      ...it,
      rx: Math.max(0, it.origX - minX),
      ry: Math.max(0, it.origY - minY),
    }))
    .sort((a, b) => {
      const rowBucketA = Math.floor(a.ry / 24);
      const rowBucketB = Math.floor(b.ry / 24);
      if (rowBucketA !== rowBucketB) return rowBucketA - rowBucketB;
      if (Math.abs(a.rx - b.rx) > 1) return a.rx - b.rx;
      return a.panelIdx - b.panelIdx;
    });

  const GAP = 12;
  const placed: Array<{
    panelIdx: number;
    px: number;
    py: number;
    w: number;
    h: number;
    rx: number;
    ry: number;
    shiftX: number;
    shiftY: number;
    grid: CompactGridMetrics;
    cells: PopupCellLayout[];
  }> = [];

  for (const item of sorted) {
    const w = item.grid.naturalWidth;
    const h = item.grid.naturalHeight;

    // Inherit horizontal shift from an already-placed panel directly above in the same column
    // (e.g. MVP HUD 4.0 links & badges sitting beneath 3bet Pot/BVB follow 3bet Pot smoothly).
    let inheritShiftX = 0;
    let bestAboveDist = Infinity;
    for (const prev of placed) {
      if (item.ry > prev.ry + 40 && item.rx >= prev.rx - 24 && item.rx <= prev.rx + prev.w + 80) {
        const d = item.ry - prev.ry;
        if (d < bestAboveDist) {
          bestAboveDist = d;
          inheritShiftX = prev.shiftX;
        }
      }
    }

    let px = Math.round(item.rx + inheritShiftX);
    let py = Math.round(item.ry);

    // Collision-free push along original dominant H2N3 separation axis
    for (let pass = 0; pass < 12; pass++) {
      let moved = false;
      for (const prev of placed) {
        const hOverlap = px < prev.px + prev.w + GAP && prev.px < px + w + GAP;
        const vOverlap = py < prev.py + prev.h + GAP && prev.py < py + h + GAP;
        if (hOverlap && vOverlap) {
          const origDx = Math.abs(item.rx - prev.rx);
          const origDy = Math.abs(item.ry - prev.ry);
          if (origDx >= origDy) {
            px = Math.max(px, prev.px + prev.w + GAP);
          } else {
            py = Math.max(py, prev.py + prev.h + GAP);
          }
          moved = true;
        }
      }
      if (!moved) break;
    }

    // Clamp excessive empty vertical gap if a panel sits right below another panel in its column
    // whose actual rendered height is smaller than raw H2N3 Y coordinate (prevents awkward voids).
    let closestBottomAbove = -1;
    for (const prev of placed) {
      const horizAligned = px < prev.px + prev.w + 40 && prev.px < px + w + 40;
      if (horizAligned && prev.py + prev.h <= py) {
        closestBottomAbove = Math.max(closestBottomAbove, prev.py + prev.h);
      }
    }
    if (closestBottomAbove >= 0 && py - closestBottomAbove > 28) {
      const tightPy = closestBottomAbove + GAP;
      const collidesAtTight = placed.some(
        (prev) =>
          px < prev.px + prev.w + GAP &&
          prev.px < px + w + GAP &&
          tightPy < prev.py + prev.h + GAP &&
          prev.py < tightPy + h + GAP
      );
      if (!collidesAtTight) {
        py = tightPy;
      }
    }

    // Same horizontal compaction: don't leave >28px empty chasm to the right of a left neighbor
    let closestRightLeft = -1;
    for (const prev of placed) {
      const vertAligned = py < prev.py + prev.h + 40 && prev.py < py + h + 40;
      if (vertAligned && prev.px + prev.w <= px) {
        closestRightLeft = Math.max(closestRightLeft, prev.px + prev.w);
      }
    }
    if (closestRightLeft >= 0 && px - closestRightLeft > 28 && inheritShiftX === 0 && item.ry <= 30) {
      const tightPx = closestRightLeft + GAP;
      const collidesAtTight = placed.some(
        (prev) =>
          tightPx < prev.px + prev.w + GAP &&
          prev.px < tightPx + w + GAP &&
          py < prev.py + prev.h + GAP &&
          prev.py < py + h + GAP
      );
      if (!collidesAtTight) {
        px = tightPx;
      }
    }

    placed.push({
      panelIdx: item.panelIdx,
      px,
      py,
      w,
      h,
      rx: item.rx,
      ry: item.ry,
      shiftX: px - item.rx,
      shiftY: py - item.ry,
      grid: item.grid,
      cells: item.cells,
    });
  }

  const basePx = Math.min(...placed.map((p) => p.px));
  const basePy = Math.min(...placed.map((p) => p.py));
  const panels: PlacedPopupPanel[] = placed.map((p) => ({
    panelIdx: p.panelIdx,
    x: p.px - basePx,
    y: p.py - basePy,
    grid: p.grid,
    cells: p.cells,
  }));

  const naturalWidth = Math.max(...panels.map((p) => p.x + p.grid.naturalWidth));
  const naturalHeight = Math.max(...panels.map((p) => p.y + p.grid.naturalHeight));

  return {
    isMulti: true,
    panels,
    naturalWidth,
    naturalHeight,
  };
}

interface PopupSheetGridProps {
  cells: PopupCellLayout[];
  pageBackground?: string | null;
  grid: CompactGridMetrics;
  isH2nNative: boolean;
  evaluatedCells: Record<string, EvaluatedCellDto>;
  evaluating?: boolean;
  showSamples: boolean;
  popupDecimals: PopupDecimals;
  inspectedCellId: string | null;
  popupIdsSet: Set<number>;
  onActivateCell: (cell: PopupCellLayout, resolvedStatId: string | null, canInspect: boolean, hasAssignedPopup: boolean) => void;
  onCellMouseEnter: (e: React.MouseEvent<HTMLDivElement>, cell: PopupCellLayout, ev: EvaluatedCellDto) => void;
  onCellMouseMove: (e: React.MouseEvent<HTMLDivElement>) => void;
  onCellMouseLeave: () => void;
}

/**
 * Memoized pure grid renderer: isolates 300–1200 popup cells from window resize,
 * tooltip mouse-move, and toolbar popover re-renders so dragging the window edge stays 60–120 FPS!
 */
const PopupSheetGrid = React.memo<PopupSheetGridProps>(
  ({
    cells,
    pageBackground,
    grid,
    isH2nNative,
    evaluatedCells,
    evaluating = false,
    showSamples,
    popupDecimals,
    inspectedCellId,
    popupIdsSet,
    onActivateCell,
    onCellMouseEnter,
    onCellMouseMove,
    onCellMouseLeave,
  }) => {
    const { tr } = useI18n();
    return (
      <div
        className={`pop-grid${isH2nNative ? ' h2n-native' : ''}${grid.panelIsDense ? ' dense-pad' : ''}`}
        style={{
          gridTemplateColumns: grid.colTracks,
          gridTemplateRows: grid.rowTracks,
          width: `${grid.naturalWidth}px`,
          height: `${grid.naturalHeight}px`,
          backgroundColor: pageBackground || (isH2nNative ? '#2c2c2c' : undefined),
        }}
      >
        {cells.map((cell) => {
          const statLike = isStatLikeCell(cell);
          const displayLabel = cleanText(cell.text ?? cell.label);
          const isBlank =
            !statLike &&
            !displayLabel &&
            cell.kind === 'empty' &&
            !cell.style?.bg &&
            !cell.style?.border_sides;
          if (isBlank) return null;

          const relRow = cell.row - grid.minRow;
          const relCol = cell.col - grid.minCol;
          if (relRow < 0 || relCol < 0 || relRow >= grid.rows || relCol >= grid.cols) return null;

          const colSpan = Math.max(1, cell.col_span || 1);
          const rowSpan = Math.max(1, cell.row_span || 1);
          // NEVER mount cells into collapsed 0px gap tracks (padding would spill 12px over next column!)
          let spanW = 0;
          for (let k = relCol; k < Math.min(grid.cols, relCol + colSpan); k++) spanW += grid.colWidths[k];
          let spanH = 0;
          for (let k = relRow; k < Math.min(grid.rows, relRow + rowSpan); k++) spanH += grid.rowHeights[k];
          if (spanW <= 0 || spanH <= 0) return null;

          const ev = evaluatedCells[cell.cell_id];
          const resolvedStatId = ev?.stat_id || cell.stat_id || null;
          const canInspect = Boolean(statLike && resolvedStatId && cell.inspectable !== false);
          const isSelected = inspectedCellId === cell.cell_id;

          const alignCls =
            !statLike && relCol === 0 && colSpan === 1 && !cell.style?.align
              ? 'align-left'
              : cell.style?.align === 'left'
                ? 'align-left'
                : cell.style?.align === 'right'
                  ? 'align-right'
                  : 'align-center';

          const fg = statLike
            ? ev?.no_data
              ? 'var(--faint)'
              : resolveColorRange(cell, ev)
            : (cell.style?.fg ?? undefined);

          const clampedFontSize =
            cell.style?.font_size != null ? resolveCellFontSize(cell, statLike, isH2nNative) : undefined;

          const isEmptyFiller =
            !statLike &&
            !displayLabel &&
            cell.kind !== 'badge' &&
            cell.kind !== 'diagram_preflop' &&
            cell.kind !== 'diagram_postflop';

          const borderStyles = cellBorderStyles(
            cell.style?.border_sides,
            cell.style?.border_color,
            cell.style?.border_width
          );

          const customStyle: React.CSSProperties = {
            gridRow: `${relRow + 1} / span ${rowSpan}`,
            gridColumn: `${relCol + 1} / span ${colSpan}`,
            backgroundColor: cell.style?.bg || undefined,
            color: fg,
            fontSize: clampedFontSize ? `${clampedFontSize}px` : undefined,
            fontWeight: cell.style?.bold ? (isH2nNative ? 700 : 750) : isH2nNative ? (statLike ? 500 : 450) : undefined,
            textDecoration: cell.style?.underline ? 'underline' : undefined,
            ...borderStyles,
          };

          const isHeaderText =
            !isH2nNative &&
            cell.kind === 'text' &&
            !isEmptyFiller &&
            (cell.style?.bold || relRow === 0 || colSpan > 1);

          const minS = Math.max(10, ev?.min_sample ?? cell.style?.min_sample ?? 0);
          const isLowSample = Boolean(
            statLike &&
              cell.kind !== 'hands_counter' &&
              ev &&
              !ev.no_data &&
              (ev.below_min_sample || (ev.opps > 0 && ev.opps < minS))
          );

          const hasAssignedPopup =
            cell.assigned_popup_id != null && popupIdsSet.has(cell.assigned_popup_id);
          const isClickable = canInspect || hasAssignedPopup;

          const cls = [
            'pop-cell',
            alignCls,
            statLike
              ? 'stat-cell'
              : cell.kind === 'empty' || isEmptyFiller
                ? 'spacer-cell'
                : isHeaderText
                  ? 'header-cell'
                  : 'text-cell',
            isClickable ? 'clickable' : '',
            isLowSample ? 'low-sample' : '',
            isSelected ? 'selected' : '',
          ]
            .filter(Boolean)
            .join(' ');

          return (
            <div
              key={cell.cell_id}
              data-cell-id={cell.cell_id}
              className={cls}
              style={customStyle}
              role={isClickable ? 'button' : undefined}
              tabIndex={isClickable ? 0 : undefined}
              title={!statLike && displayLabel ? displayLabel : undefined}
              onClick={
                isClickable
                  ? () => onActivateCell(cell, resolvedStatId, canInspect, hasAssignedPopup)
                  : undefined
              }
              onKeyDown={
                isClickable
                  ? (e) => {
                      if (e.key === 'Enter' || e.key === ' ') {
                        e.preventDefault();
                        onActivateCell(cell, resolvedStatId, canInspect, hasAssignedPopup);
                      }
                    }
                  : undefined
              }
              onMouseEnter={statLike && ev ? (e) => onCellMouseEnter(e, cell, ev) : undefined}
              onMouseMove={statLike && ev ? onCellMouseMove : undefined}
              onMouseLeave={statLike && ev ? onCellMouseLeave : undefined}
            >
              {statLike ? (
                (() => {
                  const formattedVal = ev ? formatStatDisplay(ev.display, popupDecimals) : evaluating ? '…' : '--';
                  const isLongVal = formattedVal.length >= 7 && colSpan === 1;
                  return (
                    <span
                      className="pop-cell-val"
                      style={
                        isLongVal
                          ? { fontSize: '9.8px', letterSpacing: '-0.03em' }
                          : undefined
                      }
                    >
                      {formattedVal}
                      {showSamples && ev && ev.opps > 0 ? (
                        <small className="pop-cell-sample">{compactSample(ev.opps)}</small>
                      ) : null}
                    </span>
                  );
                })()
              ) : cell.kind === 'badge' ? (
                isH2nNative ? (
                  <span className="pop-cell-text pop-h2n-badge">{displayLabel || '★'}</span>
                ) : (
                  <span className="pd-badge gold" style={{ fontSize: 10 }}>
                    {displayLabel || tr('Бейдж', 'Badge')}
                  </span>
                )
              ) : cell.kind === 'diagram_preflop' || cell.kind === 'diagram_postflop' ? (
                <span className="pd-badge blue" style={{ fontSize: 10 }}>
                  {cell.kind === 'diagram_preflop' ? '13×13' : tr('Постфлоп', 'Postflop')}
                </span>
              ) : (
                <span className="pop-cell-text">{displayLabel}</span>
              )}
            </div>
          );
        })}
      </div>
    );
  }
);
PopupSheetGrid.displayName = 'PopupSheetGrid';

export const PopupsView: React.FC<PopupsViewProps> = ({
  visible = true,
  detachedMode = false,
  initialPopupId = null,
  initialPageId = null,
  initialZoom = null,
  activeDbPath = null,
  onDetachPopup,
  dbLoaded = true,
  subjectReady = true,
  dbKey,
  totalHands,
  popupsRev = 0,
  sizingRev = 0,
  subjectsRev = 0,
  pendingSelectPopupId = null,
  onConsumedSelectPopupId,
  subject,
  filter,
  catalog,
  numericFields,
  h2nConfigPath,
  onChangeH2nConfigPath,
  bulochkaStatus,
  subjectLabel,
  onSendHandsToVychitka,
  onOpenExport,
  onOpenStudySet,
  onCatalogChanged,
  onSizingChanged,
  onOpenSettings,
  onOpenDatabase,
  onOpenHand,
  starredMap,
  starredFolders = [],
  onToggleStar,
  onAssignStarFolder,
  onActivePopupChanged,
  onActivePageChanged,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [popups, setPopups] = useState<PopupSummaryDto[]>([]);
  const [creatingStarter, setCreatingStarter] = useState(false);
  const [importingPack, setImportingPack] = useState(false);
  const [popupsLoaded, setPopupsLoaded] = useState(false);
  const [popupLoadError, setPopupLoadError] = useState<string | null>(null);
  const [activePopupId, setActivePopupId] = useState<number | null>(() =>
    detachedMode && initialPopupId != null ? initialPopupId : null
  );
  const [popupDetail, setPopupDetail] = useState<PopupDetailDto | null>(null);
  const [activePageId, setActivePageId] = useState<string | null>(() =>
    detachedMode && initialPageId != null ? initialPageId : null
  );
  const detachedInitUsedRef = useRef(false);
  const initialPageAppliedRef = useRef(false);

  const selectPageFromUser = useCallback((pageId: string) => {
    setActivePageId(pageId);
  }, []);
  const [localPopupRev, setLocalPopupRev] = useState(0);
  const pendingAddedPageRef = useRef<{ popupId: number; pageId: string } | null>(null);
  const [popupSearch, setPopupSearch] = useState('');
  const [pageSearch, setPageSearch] = useState('');
  const [tabSearchOpen, setTabSearchOpen] = useState(false);
  const lastPageByGroupRef = useRef<Map<string, string>>(new Map());

  const [evaluatedCells, setEvaluatedCells] = useState<Record<string, EvaluatedCellDto>>({});
  const [evalMeta, setEvalMeta] = useState<{
    evalMs: number;
    totalHands: number;
    subjectLabel: string;
  } | null>(null);
  const [evaluating, setEvaluating] = useState(false);
  const [evalCancelled, setEvalCancelled] = useState(false);
  const [evalError, setEvalError] = useState<string | null>(null);
  const [evalElapsedSec, setEvalElapsedSec] = useState(0);
  const [evalRetryNonce, setEvalRetryNonce] = useState(0);
  const evalAbortRef = useRef<AbortController | null>(null);
  const evalSeqRef = useRef(0);
  const evaluatedPagesRef = useRef<Set<string>>(new Set());

  const [zoomMode, setZoomModeState] = useState<ZoomMode>(() => {
    if (detachedMode) {
      const savedDetached = readStoredDetachedZoomMode();
      if (savedDetached !== null) return savedDetached;
      if (initialZoom != null) return normalizeZoomMode(initialZoom);
    }
    return readStoredZoomMode();
  });
  const setZoomMode = useCallback(
    (next: ZoomMode) => {
      setZoomModeState(next);
      if (detachedMode) {
        writeStoredDetachedZoomMode(next);
      } else {
        writeStoredZoomMode(next);
      }
    },
    [detachedMode]
  );
  const [inspectorWide, setInspectorWide] = useState<boolean>(() => {
    const pref = getUiPref<boolean | null>('popup_inspector_wide', null);
    if (typeof pref === 'boolean') return pref;
    try {
      return window.localStorage.getItem(INSPECTOR_WIDE_KEY) === '1';
    } catch {
      return false;
    }
  });
  const toggleInspectorWide = useCallback(() => {
    setInspectorWide((cur) => {
      const next = !cur;
      setUiPref('popup_inspector_wide', next);
      try {
        window.localStorage.setItem(INSPECTOR_WIDE_KEY, next ? '1' : '0');
      } catch {
        // ignore
      }
      return next;
    });
  }, []);
  const [showSamples, setShowSamples] = useState<boolean>(() => {
    const pref = getUiPref<boolean | null>('popup_show_samples', null);
    if (typeof pref === 'boolean') return pref;
    try {
      return window.localStorage.getItem(SHOW_SAMPLES_KEY) === '1';
    } catch {
      return false;
    }
  });
  const [popupDecimals, setPopupDecimalsState] = useState<PopupDecimals>(() => readStoredPopupDecimals());

  useEffect(() => {
    const syncDecimals = () => setPopupDecimalsState(readStoredPopupDecimals());
    const onStorage = (e: StorageEvent) => {
      if (e.key === POPUP_DECIMALS_KEY || e.key === 'h2n5:pref:popup_decimals') {
        syncDecimals();
      }
    };
    const unsubPrefs = subscribeUiPrefs(() => {
      if (detachedMode) {
        const dz = readStoredDetachedZoomMode();
        if (dz !== null) setZoomModeState(dz);
      } else {
        setZoomModeState(readStoredZoomMode());
      }
      const wide = getUiPref<boolean | null>('popup_inspector_wide', null);
      if (typeof wide === 'boolean') setInspectorWide(wide);
      const samples = getUiPref<boolean | null>('popup_show_samples', null);
      if (typeof samples === 'boolean') setShowSamples(samples);
      syncDecimals();
    });
    window.addEventListener(POPUP_DECIMALS_EVENT, syncDecimals);
    window.addEventListener('storage', onStorage);
    return () => {
      unsubPrefs();
      window.removeEventListener(POPUP_DECIMALS_EVENT, syncDecimals);
      window.removeEventListener('storage', onStorage);
    };
  }, [detachedMode]);

  const [moreMenuOpen, setMoreMenuOpen] = useState(false);
  const [zoomMenuOpen, setZoomMenuOpen] = useState(false);
  const [popupPickerOpen, setPopupPickerOpen] = useState(false);
  const moreMenuRef = useRef<HTMLDivElement | null>(null);
  const zoomMenuRef = useRef<HTMLDivElement | null>(null);
  const tabSearchRef = useRef<HTMLDivElement | null>(null);
  const popupPickerRef = useRef<HTMLDivElement | null>(null);
  const closePopupPicker = useCallback(() => {
    setPopupPickerOpen(false);
    setPopupSearch('');
  }, []);
  const closeTabSearch = useCallback(() => {
    setTabSearchOpen(false);
    setPageSearch('');
  }, []);
  const closeZoomMenu = useCallback(() => setZoomMenuOpen(false), []);
  const closeMoreMenu = useCallback(() => {
    setMoreMenuOpen(false);
    setConfirmDeletePopupId(null);
  }, []);

  const [importOpen, setImportOpen] = useState(false);
  const [importAutoScan, setImportAutoScan] = useState(false);
  const [catalogOpen, setCatalogOpen] = useState(false);
  const [catalogMode, setCatalogMode] = useState<PopupCatalogModalMode>('browse');
  const [pendingPackConflict, setPendingPackConflict] = useState<{
    filePath: string;
    conflicts: string[];
    customStatConflicts?: string[];
    presetConflicts?: string[];
    aliasConflicts?: string[];
    sizingBucketsConflict?: boolean;
  } | null>(null);
  const [statBuilderOpen, setStatBuilderOpen] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [editorState, setEditorState] = useState<{
    mode: 'create' | 'edit';
    popupId?: number;
    raw?: RawPopupResponse;
    template?: PopupTemplateKind;
  } | null>(null);
  const [openingEditor, setOpeningEditor] = useState(false);
  const [confirmDeletePopupId, setConfirmDeletePopupId] = useState<number | null>(null);

  const [inspected, setInspected] = useState<{
    cellId: string;
    statId: string;
    label: string;
    rawId: string;
  } | null>(null);

  const [tooltip, setTooltip] = useState<{
    x: number;
    y: number;
    cell: PopupCellLayout;
    ev: EvaluatedCellDto;
    title: string;
  } | null>(null);

  const canvasScrollRef = useRef<HTMLDivElement | null>(null);
  const sheetSizerRef = useRef<HTMLDivElement | null>(null);
  const sheetFrameRef = useRef<HTMLDivElement | null>(null);
  const zoomLabelRef = useRef<HTMLSpanElement | null>(null);
  const [autoZoomPct, setAutoZoomPct] = useState<number | null>(null);
  const lastAutoZoomPctRef = useRef<number | null>(null);
  const availWRef = useRef<number>(0);
  const availHRef = useRef<number>(0);
  const currentScaleRef = useRef<number>(1.0);
  const fitWidthOnlyRef = useRef<boolean>(false);
  const inspectedRef = useRef(inspected);
  inspectedRef.current = inspected;
  const activePageRef = useRef<PopupPageLayout | null>(null);
  const tooltipElRef = useRef<HTMLDivElement | null>(null);
  const tooltipPosRef = useRef<{ x: number; y: number }>({ x: 0, y: 0 });
  const trRef = useRef(tr);
  trRef.current = tr;
  const langRef = useRef<'ru' | 'en'>(lang);
  langRef.current = lang;
  const onNotifyRef = useRef(onNotify);
  onNotifyRef.current = onNotify;
  const onActivePopupChangedRef = useRef(onActivePopupChanged);
  onActivePopupChangedRef.current = onActivePopupChanged;
  const onActivePageChangedRef = useRef(onActivePageChanged);
  onActivePageChangedRef.current = onActivePageChanged;
  const onConsumedSelectPopupIdRef = useRef(onConsumedSelectPopupId);
  onConsumedSelectPopupIdRef.current = onConsumedSelectPopupId;
  const popupsRevRef = useRef(popupsRev);
  popupsRevRef.current = popupsRev;
  const lastLoadedPopupsRevRef = useRef<number | null>(null);
  const authFailedRef = useRef(false);

  // Register coordinated LIFO Escape handler for inspected stat modal (AnchoredPopover handles toolbar popovers)
  useEffect(() => {
    if (!visible || !inspected) return;
    return registerEscapeHandler(() => setInspected(null));
  }, [visible, Boolean(inspected)]);

  const toggleSamples = () => {
    setShowSamples((cur) => {
      const next = !cur;
      setUiPref('popup_show_samples', next);
      try {
        window.localStorage.setItem(SHOW_SAMPLES_KEY, next ? '1' : '0');
      } catch {
        // ignore
      }
      return next;
    });
  };

  // Always reset horizontal scroll to left edge on page change so left labels are never cut off
  useEffect(() => {
    if (canvasScrollRef.current) {
      canvasScrollRef.current.scrollLeft = 0;
    }
  }, [activePageId]);

  // When Cell Inspector overlay opens, gently scroll clicked right-side cell into visible left half
  useEffect(() => {
    if (!inspected) return;
    const raf = window.requestAnimationFrame(() => {
      const scroller = canvasScrollRef.current;
      if (!scroller) return;
      const cellEl = scroller.querySelector<HTMLElement>(
        `[data-cell-id="${CSS.escape(inspected.cellId)}"]`
      );
      if (!cellEl) return;
      const sRect = scroller.getBoundingClientRect();
      const cRect = cellEl.getBoundingClientRect();
      const overlayEl = document.querySelector<HTMLElement>('.pop-inspector-overlay');
      const overlayW = overlayEl
        ? overlayEl.getBoundingClientRect().width
        : Math.min(740, Math.max(560, window.innerWidth * 0.48));
      const safeRight = sRect.right - overlayW - 18;
      if (safeRight > sRect.left + 80 && cRect.right > safeRight) {
        scroller.scrollBy({ left: cRect.right - safeRight, behavior: 'smooth' });
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [inspected?.cellId]);

  const loadPopupList = useCallback(
    async (selectId?: number, signal?: AbortSignal) => {
      try {
        setPopupLoadError(null);
        const res = await api.listPopups(signal);
        if (signal?.aborted) return;
        authFailedRef.current = false;
        lastLoadedPopupsRevRef.current = popupsRevRef.current;
        setPopups(res.popups);
        if (selectId != null) {
          setActivePopupId(selectId);
        } else if (res.popups.length > 0) {
          setActivePopupId((prev) => {
            if (
              detachedMode &&
              !detachedInitUsedRef.current &&
              initialPopupId != null &&
              res.popups.some((p) => p.popup_id === initialPopupId)
            ) {
              detachedInitUsedRef.current = true;
              return initialPopupId;
            }
            detachedInitUsedRef.current = true;
            if (prev != null && res.popups.some((p) => p.popup_id === prev)) {
              return prev;
            }
            if (!detachedMode) {
              const savedId = readLastPopupId();
              if (savedId != null && res.popups.some((p) => p.popup_id === savedId)) {
                return savedId;
              }
            }
            return res.popups[0].popup_id;
          });
        } else {
          setActivePopupId(null);
          setPopupDetail(null);
        }
      } catch (err: unknown) {
        if (signal?.aborted) return;
        if (err instanceof ApiError && err.status === 401) {
          authFailedRef.current = true;
        }
        const msg =
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось загрузить список попапов', 'Failed to load popups list');
        setPopupLoadError(msg);
        onNotifyRef.current('bad', msg);
      } finally {
        if (!signal?.aborted) setPopupsLoaded(true);
      }
    },
    [detachedMode, initialPopupId]
  );

  useEffect(() => {
    if (authFailedRef.current) return;
    if (lastLoadedPopupsRevRef.current === popupsRev) return;
    const ac = new AbortController();
    void loadPopupList(undefined, ac.signal);
    return () => ac.abort();
  }, [popupsRev, loadPopupList]);

  useEffect(() => {
    if (pendingSelectPopupId == null) return;
    setActivePopupId(pendingSelectPopupId);
    onConsumedSelectPopupIdRef.current?.();
  }, [pendingSelectPopupId]);

  const handleInstallStarter = async () => {
    setCreatingStarter(true);
    try {
      const created = await api.createStarterPopup();
      await loadPopupList(created.popup_id);
      onNotify(
        'good',
        tr(`Установлен стартовый попап «${created.name}»`, `Installed starter popup "${created.name}"`)
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка создания стартового попапа', 'Failed to create starter popup')
      );
    } finally {
      setCreatingStarter(false);
    }
  };

  const executeImportPackFile = async (filePath: string, policy: PopupConflictPolicy) => {
    setImportingPack(true);
    try {
      const res = await api.importConfigPack({
        file_path: filePath,
        import_popups: true,
        import_custom_stats: true,
        import_sizing_buckets: true,
        import_research_presets: false,
        import_aliases: false,
        popup_conflict_policy: policy,
      });
      await loadPopupList(res.first_popup_id ?? undefined);
      onCatalogChanged?.();
      if (res.sizing_buckets_updated) {
        onSizingChanged?.();
      }
      setPendingPackConflict(null);
      const renamed = res.popups_renamed ?? 0;
      const updated = res.popups_updated ?? 0;
      const skipped = res.popups_skipped ?? 0;
      const details: string[] = [];
      if (renamed > 0) details.push(tr(`копий: ${renamed}`, `copies: ${renamed}`));
      if (updated > 0) details.push(tr(`обновлено: ${updated}`, `updated: ${updated}`));
      if (skipped > 0) details.push(tr(`пропущено: ${skipped}`, `skipped: ${skipped}`));
      const suffix = details.length > 0 ? ` (${details.join(', ')})` : '';
      onNotify(
        'good',
        tr(
          `Импортировано попапов: ${res.popups_imported}${suffix}`,
          `Imported popups: ${res.popups_imported}${suffix}`
        )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка импорта пакета', 'Failed to import pack')
      );
    } finally {
      setImportingPack(false);
    }
  };

  const handleImportPackFile = async () => {
    setImportingPack(true);
    try {
      const pick = await api.pickFiles({
        title: tr('Импорт пакета попапов (.pdpack.json)', 'Import Popup Pack (.pdpack.json)'),
        multiple: false,
        filters: [{ name: 'Bulochka-h5 Pack / JSON', extensions: ['json'] }],
      });
      if (pick.cancelled || pick.paths.length === 0) return;
      const filePath = pick.paths[0];
      const conflictPref = getUiPref<'ask' | PopupConflictPolicy>(
        'h2n5:popup-import-conflict-policy',
        'ask'
      );
      if (conflictPref !== 'ask') {
        await executeImportPackFile(filePath, conflictPref);
        return;
      }
      const previewCheck = await api.importConfigPack({
        file_path: filePath,
        import_popups: true,
        import_custom_stats: true,
        import_sizing_buckets: true,
        import_research_presets: false,
        import_aliases: false,
        dry_run: true,
      });
      const conflicts = previewCheck.conflicting_popup_names ?? [];
      const customStatConflicts = previewCheck.conflicting_custom_stat_ids ?? [];
      const sizingBucketsConflict = Boolean(previewCheck.sizing_buckets_conflict);
      const total =
        previewCheck.total_conflicts ??
        conflicts.length + customStatConflicts.length + (sizingBucketsConflict ? 1 : 0);
      if (total > 0) {
        setPendingPackConflict({
          filePath,
          conflicts,
          customStatConflicts,
          sizingBucketsConflict,
        });
        return;
      }
      await executeImportPackFile(filePath, 'rename');
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка импорта пакета', 'Failed to import pack')
      );
    } finally {
      setImportingPack(false);
    }
  };

  useEffect(() => {
    // Synchronously clear previous popup layout & active tab BEFORE fetching new popup
    // so switching popups NEVER overwrites the target popup's saved tab or evaluates a stale page ID!
    setPopupDetail(null);
    setActivePageId(null);
    setEvaluatedCells({});
    setEvalMeta(null);
    setInspected(null);
    setPageSearch('');
    setTabSearchOpen(false);
    lastPageByGroupRef.current.clear();
    setPopupLoadError(null);
    if (activePopupId == null) {
      return;
    }
    if (!detachedMode) {
      writeLastPopupId(activePopupId);
    }
    const ac = new AbortController();
    api
      .getPopup(activePopupId, ac.signal)
      .then((detail) => {
        if (ac.signal.aborted) return;
        setPopupLoadError(null);
        setPopupDetail(detail);
        const pending = pendingAddedPageRef.current;
        if (pending && pending.popupId === activePopupId) {
          pendingAddedPageRef.current = null;
        }
        const wantInitialPage =
          detachedMode && !initialPageAppliedRef.current && initialPageId ? initialPageId : null;
        if (detachedMode && !initialPageAppliedRef.current) {
          initialPageAppliedRef.current = true;
        }
        const savedPageId = detachedMode ? null : readLastPageForPopup(activePopupId);
        const restored =
          pending &&
          pending.popupId === activePopupId &&
          detail.pages.some((p) => p.id === pending.pageId)
            ? pending.pageId
            : wantInitialPage && detail.pages.some((p) => p.id === wantInitialPage)
              ? wantInitialPage
              : savedPageId && detail.pages.some((p) => p.id === savedPageId)
                ? savedPageId
                : (detail.pages[0]?.id ?? null);
        setActivePageId(restored);
      })
      .catch((err: unknown) => {
        if (!ac.signal.aborted) {
          const msg =
            err instanceof Error
              ? err.message
              : trRef.current('Ошибка загрузки макета попапа', 'Failed to load popup layout');
          setPopupLoadError(msg);
          onNotifyRef.current('bad', msg);
        }
      });
    return () => ac.abort();
  }, [activePopupId, popupsRev, localPopupRev, detachedMode, initialPageId]);

  const activePage: PopupPageLayout | null = useMemo(() => {
    if (!popupDetail || popupDetail.popup_id !== activePopupId) return null;
    return popupDetail.pages.find((p) => p.id === activePageId) ?? popupDetail.pages[0] ?? null;
  }, [popupDetail, activePopupId, activePageId]);

  const pageTree = useMemo(() => buildPageTree(popupDetail?.pages ?? []), [popupDetail]);

  const activeChain = useMemo(() => {
    if (!activePage || pageTree.roots.length === 0) return [];
    return findActiveNodeChain(pageTree.roots, activePage.id);
  }, [pageTree, activePage]);

  const tabDividerSet = useMemo(
    () => new Set(popupDetail?.tab_dividers_before ?? []),
    [popupDetail]
  );

  // Persist active tab strictly when it belongs to the currently loaded popup,
  // and remember last-viewed sub-tab for every group on the active chain (just like H2N3 TabControl!)
  useEffect(() => {
    onActivePopupChangedRef.current?.(activePopupId);
  }, [activePopupId]);

  useEffect(() => {
    onActivePageChangedRef.current?.(activePage?.id ?? null);
  }, [activePage?.id]);

  useEffect(() => {
    if (
      activePopupId != null &&
      popupDetail?.popup_id === activePopupId &&
      activePageId &&
      popupDetail.pages.some((p) => p.id === activePageId)
    ) {
      if (!detachedMode) {
        writeLastPageForPopup(activePopupId, activePageId);
      }
      for (const node of activeChain) {
        if (node.children.length > 0) {
          lastPageByGroupRef.current.set(node.key, activePageId);
        }
      }
    }
  }, [detachedMode, activePopupId, popupDetail, activePageId, activeChain]);

  const activateTabNode = useCallback(
    (node: PageTreeNode) => {
      if (node.children.length === 0 && node.page) {
        selectPageFromUser(node.page.id);
        return;
      }
      const remembered = lastPageByGroupRef.current.get(node.key);
      if (remembered && subtreeContainsPage(node, remembered)) {
        selectPageFromUser(remembered);
        return;
      }
      const first = node.page ?? firstLeafPage(node);
      if (first) selectPageFromUser(first.id);
    },
    [selectPageFromUser]
  );

  const filteredPopups = useMemo(() => {
    const q = popupSearch.trim().toLowerCase();
    if (!q) return popups;
    return popups.filter((p) => displayPopupName(p.name).toLowerCase().includes(q));
  }, [popups, popupSearch]);

  const { quickJumpPages, quickJumpTotal } = useMemo(() => {
    if (!popupDetail) return { quickJumpPages: [], quickJumpTotal: 0 };
    const q = pageSearch.trim().toLowerCase();
    const matched = !q
      ? popupDetail.pages
      : popupDetail.pages.filter(
          (p) =>
            cleanText(p.title).toLowerCase().includes(q) ||
            cleanText(p.path).toLowerCase().includes(q)
        );
    return {
      quickJumpPages: matched.slice(0, 40),
      quickJumpTotal: matched.length,
    };
  }, [popupDetail, pageSearch]);

  const rootTabPlacement: PopupTabsPlacement | 'none' = useMemo(() => {
    if (!popupDetail || pageTree.roots.length <= 1) return 'none';
    if (popupDetail.tabs_placement) return popupDetail.tabs_placement;
    return pageTree.isHierarchical || pageTree.roots.length > 6 ? 'left_top' : 'top_left';
  }, [popupDetail, pageTree]);

  // Sub-tab levels below root (e.g. Level 1 = Global | Stats&Targets, Level 2 if deeper)
  const subTabLevels = useMemo(() => {
    const levels: Array<{
      parentKey: string;
      placement: PopupTabsPlacement;
      items: Array<{ key: string; label: string; active: boolean; onSelect: () => void }>;
    }> = [];
    for (let idx = 0; idx < activeChain.length; idx++) {
      const node = activeChain[idx];
      if (node.children.length === 0) continue;
      const nextInChain = activeChain[idx + 1] ?? null;
      const items: Array<{ key: string; label: string; active: boolean; onSelect: () => void }> = [];
      if (node.page) {
        const selfPg = node.page;
        items.push({
          key: `${node.key}::__self__`,
          label: node.label,
          active: activePage?.id === selfPg.id && !nextInChain,
          onSelect: () => selectPageFromUser(selfPg.id),
        });
      }
      for (const ch of node.children) {
        items.push({
          key: ch.key,
          label: ch.label,
          active: nextInChain?.key === ch.key,
          onSelect: () => activateTabNode(ch),
        });
      }
      const placement =
        popupDetail?.group_tabs_placement?.[node.key] ?? ('top_left' as PopupTabsPlacement);
      levels.push({ parentKey: node.key, placement, items });
    }
    return levels;
  }, [activeChain, activePage, popupDetail, activateTabNode, selectPageFromUser]);

  const evalContextKey = useMemo(
    () =>
      JSON.stringify({
        dbKey,
        activePopupId,
        popupsRev,
        localPopupRev,
        subjectsRev,
        subject,
        filter,
      }),
    [dbKey, activePopupId, popupsRev, localPopupRev, subjectsRev, subject, filter]
  );

  const handleStatSaved = useCallback(() => {
    setLocalPopupRev((v) => v + 1);
  }, []);

  const handleStatAddedToPopup = useCallback(
    async (popupId: number, pageId: string) => {
      pendingAddedPageRef.current = { popupId, pageId };
      if (!detachedMode) {
        writeLastPageForPopup(popupId, pageId);
      }
      setLocalPopupRev((v) => v + 1);
      await loadPopupList(popupId);
      onCatalogChanged?.();
      setStatBuilderOpen(false);
    },
    [detachedMode, loadPopupList, onCatalogChanged]
  );

  const openCreatePopup = useCallback((template: PopupTemplateKind = 'blocks') => {
    setPopupPickerOpen(false);
    setMoreMenuOpen(false);
    setZoomMenuOpen(false);
    setTabSearchOpen(false);
    setInspected(null);
    setTooltip(null);
    setConfirmDeletePopupId(null);
    setEditorState({ mode: 'create', template });
  }, []);

  const openEditPopup = useCallback(
    async (targetId: number) => {
      setOpeningEditor(true);
      try {
        const raw = await api.getPopupRaw(targetId, true);
        setPopupPickerOpen(false);
        setMoreMenuOpen(false);
        setZoomMenuOpen(false);
        setTabSearchOpen(false);
        setInspected(null);
        setTooltip(null);
        setConfirmDeletePopupId(null);
        setEditorState({ mode: 'edit', popupId: targetId, raw });
      } catch (err: unknown) {
        onNotify(
          'bad',
          err instanceof Error
            ? err.message
            : tr('Не удалось открыть макет попапа', 'Failed to open popup editor')
        );
      } finally {
        setOpeningEditor(false);
      }
    },
    [onNotify, tr]
  );

  const handleDuplicatePopup = useCallback(
    async (targetId: number) => {
      setPopupPickerOpen(false);
      setMoreMenuOpen(false);
      setConfirmDeletePopupId(null);
      try {
        const dup = await api.duplicatePopup(targetId);
        await loadPopupList(dup.popup_id);
        onCatalogChanged?.();
        onNotify('good', tr(`Создана копия «${dup.name}»`, `Duplicated as "${dup.name}"`));
      } catch (err: unknown) {
        onNotify(
          'bad',
          err instanceof Error
            ? err.message
            : tr('Не удалось дублировать попап', 'Failed to duplicate popup')
        );
      }
    },
    [loadPopupList, onCatalogChanged, onNotify, tr]
  );

  const handleDeletePopup = useCallback(
    async (targetId: number) => {
      try {
        await api.deletePopup(targetId);
        try {
          if (window.localStorage.getItem('h2n5:last-popup-id') === String(targetId)) {
            window.localStorage.removeItem('h2n5:last-popup-id');
          }
        } catch {
          // ignore storage error
        }
        setConfirmDeletePopupId(null);
        setMoreMenuOpen(false);
        setPopupPickerOpen(false);
        setInspected(null);
        setActivePopupId((prev) => (prev === targetId ? null : prev));
        if (activePopupId === targetId) {
          setPopupDetail(null);
          setActivePageId(null);
        }
        await loadPopupList();
        onCatalogChanged?.();
        onNotify('good', tr('Попап удалён', 'Popup deleted'));
      } catch (err: unknown) {
        onNotify(
          'bad',
          err instanceof Error ? err.message : tr('Не удалось удалить попап', 'Failed to delete popup')
        );
      }
    },
    [activePopupId, loadPopupList, onCatalogChanged, onNotify, tr]
  );

  const handleCancelEval = useCallback(() => {
    evalSeqRef.current += 1;
    evalAbortRef.current?.abort();
    evalAbortRef.current = null;
    setEvaluating(false);
    setEvalCancelled(true);
    setEvalError(null);
  }, []);

  const handleRetryEval = useCallback(() => {
    if (activePage) {
      evaluatedPagesRef.current.delete(`${evalContextKey}::${activePage.id}`);
    }
    setEvalCancelled(false);
    setEvalError(null);
    setEvalRetryNonce((n) => n + 1);
  }, [activePage, evalContextKey]);

  useEffect(() => {
    if (!evaluating) {
      setEvalElapsedSec(0);
      return;
    }
    const started = Date.now();
    setEvalElapsedSec(0);
    const id = window.setInterval(() => {
      setEvalElapsedSec(Math.floor((Date.now() - started) / 1000));
    }, 1000);
    return () => window.clearInterval(id);
  }, [evaluating]);

  // Clear ALL cached evaluated cells whenever DB, popup, subject, or filter changes so
  // switching tabs never flashes stale numbers from the previous player/format!
  useEffect(() => {
    evalSeqRef.current += 1;
    evalAbortRef.current?.abort();
    evalAbortRef.current = null;
    evaluatedPagesRef.current.clear();
    setEvaluating(false);
    setEvalCancelled(false);
    setEvalError(null);
    setEvaluatedCells({});
    setEvalMeta(null);
  }, [evalContextKey]);

  useEffect(() => {
    if (!visible || !subjectReady) {
      evalSeqRef.current += 1;
      evalAbortRef.current?.abort();
      evalAbortRef.current = null;
      setEvaluating(false);
      return;
    }
    if (activePopupId == null || !activePage || popupDetail?.popup_id !== activePopupId) {
      evalSeqRef.current += 1;
      evalAbortRef.current?.abort();
      evalAbortRef.current = null;
      setEvaluating(false);
      return;
    }
    const evalSig = `${evalContextKey}::${activePage.id}`;
    if (evaluatedPagesRef.current.has(evalSig)) {
      evalSeqRef.current += 1;
      evalAbortRef.current = null;
      setEvaluating(false);
      return;
    }

    evalAbortRef.current?.abort();
    const ac = new AbortController();
    evalAbortRef.current = ac;
    const seq = ++evalSeqRef.current;
    setEvaluating(true);
    setEvalCancelled(false);
    setEvalError(null);
    api
      .evaluatePopup(
        activePopupId,
        {
          subject,
          filter,
          page_ids: [activePage.id],
        },
        ac.signal
      )
      .then((res) => {
        if (ac.signal.aborted || evalSeqRef.current !== seq) return;
        evaluatedPagesRef.current.add(evalSig);
        setEvaluatedCells((prev) => ({ ...prev, ...res.cells }));
        setEvalMeta({
          evalMs: res.eval_ms,
          totalHands: res.total_hands,
          subjectLabel: res.subject_label,
        });
      })
      .catch((err: unknown) => {
        if (ac.signal.aborted || evalSeqRef.current !== seq) return;
        if (err instanceof ApiError && (err.code === 'CANCELLED' || err.status === 499)) {
          setEvalCancelled(true);
          setEvalError(null);
          return;
        }
        const msg = err instanceof Error ? err.message : trRef.current('Ошибка расчёта попапа', 'Popup evaluation failed');
        setEvalError(msg);
        onNotifyRef.current('bad', msg);
      })
      .finally(() => {
        if (evalSeqRef.current === seq) {
          if (evalAbortRef.current === ac) evalAbortRef.current = null;
          setEvaluating(false);
        }
      });
    return () => {
      ac.abort();
      if (evalAbortRef.current === ac) evalAbortRef.current = null;
    };
  }, [
    visible,
    subjectReady,
    evalContextKey,
    evalRetryNonce,
    activePopupId,
    popupDetail,
    activePage,
    subject,
    filter,
  ]);

  const isH2nNative = popupDetail?.source === 'h2n3';

  const pageCanvas = useMemo(() => {
    if (!activePage) return null;
    return computePageCanvas(activePage, showSamples, isH2nNative);
  }, [activePage, showSamples, isH2nNative]);

  const frameOuterW = pageCanvas ? pageCanvas.naturalWidth + (isH2nNative ? 16 : 2) : 0;
  const frameOuterH = pageCanvas ? pageCanvas.naturalHeight + (isH2nNative ? 12 : 2) : 0;

  activePageRef.current = activePage;

  const popupIdsSet = useMemo(() => new Set(popups.map((p) => p.popup_id)), [popups]);

  const stepPopupZoom = useCallback(
    (delta: number) => {
      const base = typeof zoomMode === 'number' ? zoomMode : currentScaleRef.current;
      const stepped = Math.round((base + delta) * 20) / 20;
      const clamped = Math.max(0.5, Math.min(1.4, Math.round(stepped * 100) / 100));
      setZoomMode(clamped);
    },
    [zoomMode, setZoomMode]
  );

  // Pure DOM GPU-composited scaling via `transform: scale(...)` + ResizeObserver rAF coalescing:
  // Scales ONLY the popup grid — NEVER shrinks the top bar, sidebar, or Hands Inspector drawer!
  const applySheetScale = useCallback(
    (availW: number, availH: number, fitWidthOnly?: boolean) => {
      if (!pageCanvas) return;
      const widthOnly = fitWidthOnly ?? fitWidthOnlyRef.current;
      let scale = 1.0;
      if (typeof zoomMode === 'number') {
        scale = zoomMode;
      } else if (zoomMode === 'fit-width' || widthOnly) {
        const rawW = frameOuterW > 0 && availW > 0 ? availW / frameOuterW : 1.0;
        if (rawW < 0.995) {
          scale = Math.max(0.52, Math.min(1.0, Math.floor(rawW * 1000) / 1000));
        }
      } else {
        // 'fit': fit BOTH width AND height into the popup viewport so 56×45 dashboards (TA_2026)
        // stay 100% visible on screen while the Hands Inspector stays crisp at native 100% size!
        const sx = frameOuterW > 0 && availW > 0 ? availW / frameOuterW : 1.0;
        const sy = frameOuterH > 0 && availH > 0 ? availH / frameOuterH : 1.0;
        const raw = Math.min(1.0, sx, sy);
        if (raw < 0.995) {
          scale = Math.max(0.52, Math.floor(raw * 1000) / 1000);
        }
      }
      currentScaleRef.current = scale;
      const nextAutoPct =
        availW > 0 && availH > 0 && typeof zoomMode !== 'number'
          ? (scale < 0.995 ? Math.round(scale * 100) : null)
          : null;
      if (lastAutoZoomPctRef.current !== nextAutoPct) {
        lastAutoZoomPctRef.current = nextAutoPct;
        setAutoZoomPct(nextAutoPct);
      }
      const sizer = sheetSizerRef.current;
      const frame = sheetFrameRef.current;
      if (sizer) {
        sizer.style.width = `${Math.ceil(frameOuterW * scale)}px`;
        sizer.style.height = `${Math.ceil(frameOuterH * scale)}px`;
      }
      if (frame) {
        frame.style.transform = Math.abs(scale - 1) < 0.005 ? 'none' : `scale(${scale})`;
      }
      const lbl = zoomLabelRef.current;
      if (lbl) {
        const autoWord =
          zoomMode === 'fit-width' ? trRef.current('Ширина', 'Width') : trRef.current('Авто', 'Auto');
        lbl.textContent =
          typeof zoomMode === 'number'
            ? `${Math.round(zoomMode * 100)}%`
            : scale < 0.995
              ? `${autoWord} ${Math.round(scale * 100)}%`
              : autoWord;
      }
    },
    [pageCanvas, frameOuterW, frameOuterH, zoomMode]
  );

  const isEditing = Boolean(editorState);

  useLayoutEffect(() => {
    if (isEditing) return;
    const scroller = canvasScrollRef.current;
    if (!scroller || !pageCanvas) return;
    let rafId = 0;
    let settleTimer = 0;

    const applyNow = () => {
      const autoHeight = window.matchMedia('(max-width: 780px)').matches;
      fitWidthOnlyRef.current = autoHeight;
      const w = scroller.clientWidth - 18;
      const h = scroller.clientHeight - 16;
      if (w > 0) availWRef.current = w;
      if (h > 0 && !autoHeight) availHRef.current = h;
      applySheetScale(availWRef.current, availHRef.current, autoHeight);
    };

    applyNow();

    const ro = new ResizeObserver((entries) => {
      const entry = entries[entries.length - 1];
      const autoHeight = window.matchMedia('(max-width: 780px)').matches;
      const w = (entry ? entry.contentRect.width : scroller.clientWidth) - 18;
      const h = (entry ? entry.contentRect.height : scroller.clientHeight) - 16;
      const modeChanged = autoHeight !== fitWidthOnlyRef.current;
      fitWidthOnlyRef.current = autoHeight;
      const dw = Math.abs(w - availWRef.current);
      const dh = autoHeight ? 0 : Math.abs(h - availHRef.current);
      if (!modeChanged && ((w <= 0 && h <= 0) || (dw < 0.5 && dh < 0.5))) return;
      if (w > 0) availWRef.current = w;
      if (h > 0 && !autoHeight) availHRef.current = h;

      const frame = sheetFrameRef.current;
      if (frame) frame.classList.add('is-resizing');
      window.clearTimeout(settleTimer);
      settleTimer = window.setTimeout(() => {
        sheetFrameRef.current?.classList.remove('is-resizing');
      }, 150);

      if (!rafId) {
        rafId = window.requestAnimationFrame(() => {
          rafId = 0;
          applySheetScale(availWRef.current, availHRef.current, fitWidthOnlyRef.current);
        });
      }
    });
    ro.observe(scroller);
    return () => {
      ro.disconnect();
      if (rafId) window.cancelAnimationFrame(rafId);
      window.clearTimeout(settleTimer);
      sheetFrameRef.current?.classList.remove('is-resizing');
    };
  }, [pageCanvas, applySheetScale, isEditing]);

  // Intercept Ctrl+Wheel over the popup canvas and Ctrl +/-/0 on Popups view so zooming
  // scales ONLY the popup sheet and NEVER shrinks the whole WebView2 app / Hands Inspector!
  useEffect(() => {
    if (isEditing) return;
    const scroller = canvasScrollRef.current;
    if (!scroller) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey && !e.metaKey) return;
      e.preventDefault();
      stepPopupZoom(e.deltaY < 0 ? 0.05 : -0.05);
    };
    scroller.addEventListener('wheel', onWheel, { passive: false });
    return () => scroller.removeEventListener('wheel', onWheel);
  }, [stepPopupZoom, activePageId, isEditing]);

  useEffect(() => {
    if (!visible || importOpen || statBuilderOpen || Boolean(editorState)) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (!e.ctrlKey && !e.metaKey) return;
      const target = e.target as HTMLElement | null;
      if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.isContentEditable)) {
        return;
      }
      if (document.querySelector('.pd-modal-backdrop')) return;
      if (e.key === '-' || e.key === '_') {
        e.preventDefault();
        stepPopupZoom(-0.05);
      } else if (e.key === '=' || e.key === '+') {
        e.preventDefault();
        stepPopupZoom(0.05);
      } else if (e.key === '0') {
        e.preventDefault();
        setZoomMode('fit');
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [visible, importOpen, statBuilderOpen, editorState, stepPopupZoom, setZoomMode]);

  // Refresh the Auto/Авто label when UI language toggles
  useEffect(() => {
    applySheetScale(availWRef.current, availHRef.current);
  }, [lang, applySheetScale]);

  const handleActivateCell = useCallback(
    (
      cell: PopupCellLayout,
      resolvedStatId: string | null,
      canInspect: boolean,
      hasAssignedPopup: boolean
    ) => {
      setTooltip(null);
      const page = activePageRef.current;
      if (canInspect && resolvedStatId && page) {
        const niceLabel = humanizeClickedCellTitle(page, cell, resolvedStatId, langRef.current);
        setInspected((prev) =>
          prev?.cellId === cell.cell_id
            ? null
            : {
                cellId: cell.cell_id,
                statId: resolvedStatId,
                label: niceLabel,
                rawId: cleanText(cell.label) || resolvedStatId,
              }
        );
        return;
      }
      if (hasAssignedPopup && cell.assigned_popup_id != null) {
        setActivePopupId(cell.assigned_popup_id);
      }
    },
    []
  );

  const positionTooltipEl = useCallback((clientX: number, clientY: number) => {
    const el = tooltipElRef.current;
    if (!el) return;
    const tipW = 285;
    const tipH = 165;
    const left =
      clientX + 14 + tipW > window.innerWidth - 8
        ? Math.max(8, clientX - tipW - 14)
        : Math.max(8, clientX + 14);
    const top =
      clientY + 14 + tipH > window.innerHeight - 8
        ? Math.max(8, clientY - tipH - 10)
        : Math.max(8, clientY + 14);
    el.style.left = `${left}px`;
    el.style.top = `${top}px`;
  }, []);

  const handleCellMouseEnter = useCallback(
    (e: React.MouseEvent<HTMLDivElement>, cell: PopupCellLayout, ev: EvaluatedCellDto) => {
      if (inspectedRef.current) return;
      const page = activePageRef.current;
      if (!page) return;
      tooltipPosRef.current = { x: e.clientX, y: e.clientY };
      const niceTitle = humanizeClickedCellTitle(page, cell, ev.stat_id || cell.stat_id || '', langRef.current);
      setTooltip({ x: e.clientX, y: e.clientY, cell, ev, title: niceTitle });
    },
    []
  );

  const handleCellMouseMove = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      if (inspectedRef.current) return;
      tooltipPosRef.current = { x: e.clientX, y: e.clientY };
      positionTooltipEl(e.clientX, e.clientY);
    },
    [positionTooltipEl]
  );

  const handleCellMouseLeave = useCallback(() => {
    setTooltip(null);
  }, []);

  const handleExportXlsx = async () => {
    if (activePopupId == null || !popupDetail) return;
    setExporting(true);
    setMoreMenuOpen(false);
    try {
      const niceName = displayPopupName(popupDetail.name);
      await api.exportPopupXlsx(activePopupId, niceName, { subject, filter });
      onNotify('good', tr(`Экспортирован ${niceName}.xlsx`, `Exported ${niceName}.xlsx`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка экспорта .xlsx', 'Failed to export .xlsx'));
    } finally {
      setExporting(false);
    }
  };

  const handleExportPopupPack = async () => {
    if (activePopupId == null || !popupDetail) return;
    setExporting(true);
    setMoreMenuOpen(false);
    try {
      const niceName = displayPopupName(popupDetail.name);
      const reqBase = {
        popup_ids: [activePopupId],
        include_all_popups: false,
        include_custom_stats: false,
        auto_include_popup_custom_stats: true,
        include_sizing_buckets: false,
        include_research_presets: false,
        include_aliases: false,
        pack_name: niceName,
      };
      const previewRes = await api.exportConfigPack({
        ...reqBase,
        output_path: null,
      });
      const contentJson = JSON.stringify(previewRes.pack ?? {}, null, 2);
      const safeFile = buildBulochkaPackFilename({
        kind: 'Popup',
        label: niceName,
        contentJson,
      });
      const saveDlg = await api.saveFile({
        title: tr('Экспорт попапа (.pdpack.json)', 'Export Popup (.pdpack.json)'),
        default_name: safeFile,
        filters: [{ name: 'Bulochka-h5 Pack (.pdpack.json)', extensions: ['json'] }],
      });
      if (saveDlg.cancelled) return;

      const outputPath = saveDlg.path ?? null;
      const res = outputPath
        ? await api.exportConfigPack({
            ...reqBase,
            output_path: outputPath,
          })
        : previewRes;

      if (!outputPath && previewRes.pack) {
        const blob = new Blob([contentJson], { type: 'application/json' });
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = safeFile;
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
      }

      onNotify(
        'good',
        res.custom_stats_count > 0
          ? tr(
              `Экспортирован попап «${niceName}» (+ кастомных статов: ${res.custom_stats_count})`,
              `Exported popup "${niceName}" (+ ${res.custom_stats_count} custom stats)`
            )
          : tr(
              `Экспортирован попап «${niceName}» (.pdpack.json)`,
              `Exported popup "${niceName}" (.pdpack.json)`
            )
      );
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка экспорта попапа', 'Popup export failed')
      );
    } finally {
      setExporting(false);
    }
  };

  const openImportModal = (autoScan: boolean) => {
    setImportAutoScan(autoScan);
    setImportOpen(true);
  };

  const activePopupSummary = useMemo(
    () => popups.find((p) => p.popup_id === activePopupId) ?? null,
    [popups, activePopupId]
  );

  return (
    <>
      <div className="pop-layout">
        {/* Full-Width Stage: Compact Top Popup Picker Cell + Native H2N3 In-Sheet Tabs + Grid OR Visual Editor */}
        <section className="pd-panel pop-stage">
          {editorState ? (
            <PopupEditor
              visible={visible}
              mode={editorState.mode}
              popupId={editorState.popupId ?? null}
              popups={popups}
              initialRaw={editorState.raw ?? null}
              initialTemplate={editorState.template ?? 'blocks'}
              catalog={catalog}
              numericFields={numericFields}
              subject={subject}
              filter={filter}
              onOpenHand={onOpenHand}
              onNotify={onNotify}
              onCatalogChanged={onCatalogChanged}
              onSaved={(saved, saveAndOpen) => {
                void loadPopupList(saveAndOpen ? saved.popup_id : undefined).then(() => {
                  setLocalPopupRev((v) => v + 1);
                });
                onCatalogChanged?.();
                if (saveAndOpen) {
                  setEditorState(null);
                }
              }}
              onClose={() => setEditorState(null)}
            />
          ) : (
            <>
              {(popupDetail && activePage) || popups.length > 0 ? (
            <div className="pop-toolbar">
              <div className="pop-toolbar-meta">
                <div className="pd-popover-anchor pop-picker-anchor" ref={popupPickerRef}>
                  <button
                    type="button"
                    className={`pop-picker-trigger${popupPickerOpen ? ' is-open' : ''}`}
                    aria-expanded={popupPickerOpen}
                    aria-haspopup="listbox"
                    onClick={() => {
                      setPopupPickerOpen((v) => !v);
                      setTabSearchOpen(false);
                      setZoomMenuOpen(false);
                      setMoreMenuOpen(false);
                    }}
                    title={tr('Выбрать попап или импортировать H2N3', 'Switch popup or import H2N3')}
                  >
                    {(popupDetail?.was_encrypted ?? activePopupSummary?.was_encrypted) ? (
                      <Lock size={11} style={{ color: 'var(--accent)', flex: 'none' }} />
                    ) : null}
                    <span className="pop-picker-name">
                      {displayPopupName(popupDetail?.name ?? activePopupSummary?.name)}
                    </span>
                    {activePopupSummary ? (
                      <span className="pop-picker-count">{activePopupSummary.page_count}</span>
                    ) : null}
                    <ChevronDown size={13} className="pop-picker-chev" />
                  </button>

                  <AnchoredPopover
                    open={popupPickerOpen}
                    anchorRef={popupPickerRef}
                    onClose={closePopupPicker}
                    align="left"
                    className="pop-menu-popover pop-picker-popover"
                    ariaLabel={tr('Выбор попапа', 'Select popup')}
                  >
                    <div className="pop-picker-head">
                      <span className="pd-context-label">
                        {tr('Попапы', 'Popups')} ({popups.length})
                      </span>
                      <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <button
                          type="button"
                          className="pd-btn xs gold"
                          onClick={() => openCreatePopup('blocks')}
                          title={tr('Создать новый попап с нуля или из шаблона', 'Create a new popup from scratch or template')}
                        >
                          <Plus size={12} />
                          {tr('Новый', 'New')}
                        </button>
                        <button
                          type="button"
                          className="pd-btn xs"
                          onClick={() => {
                            closePopupPicker();
                            openImportModal(false);
                          }}
                          title={tr('Подключить попапы из Hand2Note 3 Config', 'Import popups from Hand2Note 3 Config')}
                        >
                          <FolderInput size={12} />
                          {tr('Импорт H2N3', 'Import H2N3')}
                        </button>
                      </div>
                    </div>

                    {popups.length > 8 ? (
                      <div className="pop-picker-search">
                        <Search size={12} className="pop-picker-search-icon" />
                        <input
                          autoFocus
                          className="pd-input"
                          style={{ width: '100%', paddingLeft: 25, height: 27, fontSize: 12 }}
                          value={popupSearch}
                          onChange={(e) => setPopupSearch(e.target.value)}
                          placeholder={tr('Поиск попапа...', 'Search popup...')}
                        />
                      </div>
                    ) : null}

                    <div className="pop-picker-list" role="listbox" aria-label={tr('Список попапов', 'Popups list')}>
                      {filteredPopups.map((p) => {
                        const name = displayPopupName(p.name);
                        const isActive = activePopupId === p.popup_id;
                        return (
                          <div key={p.popup_id} className="pop-popup-row">
                            <button
                              type="button"
                              role="option"
                              aria-selected={isActive}
                              className="pop-page-btn pop-popup-item"
                              aria-current={isActive ? 'true' : undefined}
                              onClick={() => {
                                setActivePopupId(p.popup_id);
                                closePopupPicker();
                              }}
                              title={name}
                            >
                              <span className="pop-popup-item-main">
                                {p.was_encrypted ? (
                                  <Lock size={11} style={{ color: 'var(--accent)', flex: 'none' }} />
                                ) : null}
                                <span className="pop-page-title">{name}</span>
                              </span>
                              <span className="pop-page-count">{p.page_count}</span>
                            </button>
                            <div className="pop-popup-row-actions">
                              <button
                                type="button"
                                className="pd-btn xs icon-only ghost"
                                title={tr('Редактировать попап', 'Edit popup')}
                                aria-label={tr(`Редактировать ${name}`, `Edit ${name}`)}
                                onClick={() => void openEditPopup(p.popup_id)}
                              >
                                <Pencil size={11} />
                              </button>
                              <button
                                type="button"
                                className="pd-btn xs icon-only ghost"
                                title={tr('Дублировать попап', 'Duplicate popup')}
                                aria-label={tr(`Дублировать ${name}`, `Duplicate ${name}`)}
                                onClick={() => void handleDuplicatePopup(p.popup_id)}
                              >
                                <Copy size={11} />
                              </button>
                            </div>
                          </div>
                        );
                      })}
                      {popupsLoaded && filteredPopups.length === 0 ? (
                        <div className="pd-empty" style={{ padding: 12, fontSize: 12 }}>
                          {popups.length === 0 ? tr('Нет попапов', 'No popups') : tr('Не найдено', 'No matches')}
                        </div>
                      ) : null}
                    </div>
                  </AnchoredPopover>
                </div>

                {activePage ? (
                  <>
                    <span className="pop-toolbar-sep">·</span>
                    <span className="pop-toolbar-page" title={formatPageBreadcrumb(activePage)}>
                      {formatPageBreadcrumb(activePage)}
                    </span>
                  </>
                ) : null}
                {evalMeta ? (
                  <>
                    <span className="pop-toolbar-sep">·</span>
                    <span className="pop-toolbar-stats">
                      {fmtInt(evalMeta.totalHands)}{' '}
                      {subject.kind === 'all' ? tr('рук-игроков', 'player-hands') : tr('рук', 'hands')} ·{' '}
                      {Math.round(evalMeta.evalMs)} {tr('мс', 'ms')}
                    </span>
                  </>
                ) : null}
                {evaluating ? (
                  <>
                    <span className="pop-eval-dot" title={tr('Расчёт...', 'Evaluating...')} />
                    <span className="pop-toolbar-stats">
                      {evalElapsedSec > 0
                        ? tr(`Расчёт ${evalElapsedSec}с`, `Eval ${evalElapsedSec}s`)
                        : tr('Расчёт…', 'Eval…')}
                    </span>
                    <button
                      type="button"
                      className="pd-btn xs"
                      style={{ marginLeft: 4, padding: '2px 7px', height: 22 }}
                      onClick={handleCancelEval}
                      title={tr('Отменить расчёт попапа', 'Cancel popup evaluation')}
                    >
                      <X size={11} />
                      {tr('Отмена', 'Cancel')}
                    </button>
                  </>
                ) : evalCancelled ? (
                  <>
                    <span className="pop-toolbar-sep">·</span>
                    <span className="pop-toolbar-stats">{tr('Расчёт отменён', 'Cancelled')}</span>
                    <button
                      type="button"
                      className="pd-btn xs"
                      style={{ marginLeft: 4, padding: '2px 7px', height: 22 }}
                      onClick={handleRetryEval}
                      title={tr('Повторить расчёт страницы', 'Retry page evaluation')}
                    >
                      <RotateCcw size={11} />
                      {tr('Повтор', 'Retry')}
                    </button>
                  </>
                ) : evalError ? (
                  <>
                    <span className="pop-toolbar-sep">·</span>
                    <span
                      className="pop-toolbar-stats"
                      style={{ color: 'var(--a-allin, #e06c75)' }}
                      title={evalError}
                    >
                      {tr('Ошибка расчёта', 'Eval failed')}
                    </span>
                    <button
                      type="button"
                      className="pd-btn xs"
                      style={{ marginLeft: 4, padding: '2px 7px', height: 22 }}
                      onClick={handleRetryEval}
                      title={tr('Повторить расчёт страницы', 'Retry page evaluation')}
                    >
                      <RotateCcw size={11} />
                      {tr('Повтор', 'Retry')}
                    </button>
                  </>
                ) : null}
              </div>

              {/* Clean right toolbar: Quick Tab Jump (if >8 tabs) + Zoom + Overflow ⋯ menu */}
              <div className="pop-toolbar-actions">
                {popupDetail && activePage && popupDetail.pages.length > 8 ? (
                  <div className="pd-popover-anchor" ref={tabSearchRef}>
                    <button
                      type="button"
                      className={`pd-btn xs icon-only ${tabSearchOpen ? 'active' : 'ghost'}`}
                      aria-expanded={tabSearchOpen}
                      aria-label={tr('Быстрый переход по вкладкам', 'Quick jump to tab')}
                      title={tr('Поиск вкладки…', 'Find tab…')}
                      onClick={() => {
                        setTabSearchOpen((v) => !v);
                        setPopupPickerOpen(false);
                        setZoomMenuOpen(false);
                        setMoreMenuOpen(false);
                      }}
                    >
                      <Search size={13} />
                    </button>
                    <AnchoredPopover
                      open={tabSearchOpen}
                      anchorRef={tabSearchRef}
                      onClose={closeTabSearch}
                      align="right"
                      className="pop-menu-popover pop-tabjump-popover"
                      ariaLabel={tr('Быстрый переход по вкладкам', 'Quick jump to tab')}
                    >
                      <div style={{ position: 'relative', display: 'flex', alignItems: 'center', marginBottom: 4 }}>
                        <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)' }} />
                        <input
                          autoFocus
                          className="pd-input"
                          style={{ width: '100%', paddingLeft: 25, height: 27, fontSize: 12 }}
                          value={pageSearch}
                          onChange={(e) => setPageSearch(e.target.value)}
                          placeholder={tr('Поиск вкладки...', 'Search tab...')}
                        />
                      </div>
                      <div className="pop-tabjump-list">
                        {quickJumpPages.map((pg) => (
                          <button
                            key={pg.id}
                            type="button"
                            className={`pop-menu-item${activePage.id === pg.id ? ' is-current' : ''}`}
                            onClick={() => {
                              selectPageFromUser(pg.id);
                              closeTabSearch();
                            }}
                          >
                            <span className="pop-page-title">{formatPageBreadcrumb(pg)}</span>
                            {activePage.id === pg.id ? <Check size={12} style={{ color: 'var(--accent)', flex: 'none' }} /> : null}
                          </button>
                        ))}
                        {quickJumpPages.length === 0 ? (
                          <div className="pd-empty" style={{ padding: 10, fontSize: 12 }}>
                            {tr('Ничего не найдено', 'No tabs match')}
                          </div>
                        ) : quickJumpTotal > quickJumpPages.length ? (
                          <div
                            className="faint"
                            data-testid="pop-tabjump-truncated"
                            style={{ padding: '6px 10px', fontSize: 11, borderTop: '1px solid var(--line)' }}
                          >
                            {tr(
                              `Показано ${quickJumpPages.length} из ${quickJumpTotal} вкладок — уточните поиск`,
                              `Showing ${quickJumpPages.length} of ${quickJumpTotal} tabs — refine search`
                            )}
                          </div>
                        ) : null}
                      </div>
                    </AnchoredPopover>
                  </div>
                ) : null}

                <div className="pd-popover-anchor pop-zoom-group" ref={zoomMenuRef}>
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    onClick={() => stepPopupZoom(-0.05)}
                    title={tr('Уменьшить только таблицу попапа (Ctrl −)', 'Zoom out popup sheet only (Ctrl −)')}
                    aria-label={tr('Уменьшить таблицу попапа', 'Zoom out popup')}
                  >
                    <Minus size={12} />
                  </button>
                  <button
                    type="button"
                    className={`pd-btn xs ${zoomMenuOpen ? 'active' : 'ghost'}`}
                    aria-expanded={zoomMenuOpen}
                    onClick={() => {
                      setZoomMenuOpen((v) => !v);
                      setPopupPickerOpen(false);
                      setMoreMenuOpen(false);
                      setTabSearchOpen(false);
                    }}
                    title={tr(
                      'Масштаб только сетки попапа (вкладка с руками всегда остаётся 100%)',
                      'Popup grid zoom only (hands drawer stays 100%)'
                    )}
                  >
                    <ZoomIn size={13} />
                    <span ref={zoomLabelRef}>
                      {zoomMode === 'fit'
                        ? (autoZoomPct != null && autoZoomPct < 100
                            ? `${tr('Авто', 'Auto')} ${autoZoomPct}%`
                            : tr('Авто', 'Auto'))
                        : zoomMode === 'fit-width'
                          ? (autoZoomPct != null && autoZoomPct < 100
                              ? `${tr('Ширина', 'Width')} ${autoZoomPct}%`
                              : tr('Ширина', 'Width'))
                          : `${Math.round(zoomMode * 100)}%`}
                    </span>
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    onClick={() => stepPopupZoom(0.05)}
                    title={tr('Увеличить только таблицу попапа (Ctrl +)', 'Zoom in popup sheet only (Ctrl +)')}
                    aria-label={tr('Увеличить таблицу попапа', 'Zoom in popup')}
                  >
                    <Plus size={12} />
                  </button>

                  <AnchoredPopover
                    open={zoomMenuOpen}
                    anchorRef={zoomMenuRef}
                    onClose={closeZoomMenu}
                    align="right"
                    className="pop-menu-popover"
                    style={{ minWidth: 195 }}
                    ariaLabel={tr('Масштаб попапа', 'Popup zoom')}
                  >
                    {([
                      { id: 'fit' as const, label: tr('Авто (весь лист)', 'Auto (fit screen)') },
                      { id: 'fit-width' as const, label: tr('По ширине', 'Fit width') },
                      { id: 0.6 as const, label: '60%' },
                      { id: 0.7 as const, label: '70%' },
                      { id: 0.8 as const, label: '80%' },
                      { id: 0.9 as const, label: '90%' },
                      { id: 1.0 as const, label: '100%' },
                      { id: 1.1 as const, label: '110%' },
                      { id: 1.2 as const, label: '120%' },
                    ]).map((opt) => (
                      <button
                        key={String(opt.id)}
                        type="button"
                        className="pop-menu-item"
                        onClick={() => {
                          setZoomMode(opt.id);
                          closeZoomMenu();
                        }}
                      >
                        <span>{opt.label}</span>
                        {zoomMode === opt.id ? <Check size={13} style={{ color: 'var(--accent)' }} /> : null}
                      </button>
                    ))}
                    <div className="pop-zoom-hint">
                      {tr(
                        'Ctrl + колесо или Ctrl +/− — масштаб только попапа',
                        'Ctrl + wheel or Ctrl +/− zooms popup only'
                      )}
                    </div>
                  </AnchoredPopover>
                </div>

                {!detachedMode && activePopupId != null ? (
                  <button
                    type="button"
                    className="pd-btn xs"
                    title={tr(
                      'Открыть попап в отдельном окне (чтобы сравнить двух игроков рядом)',
                      'Pop out popup into a separate window (compare two players side-by-side)'
                    )}
                    onClick={() => {
                      const pid = activePopupId;
                      if (pid == null) return;
                      if (onDetachPopup) {
                        onDetachPopup({
                          popupId: pid,
                          pageId: activePage?.id ?? null,
                          zoom: zoomMode,
                        });
                      } else {
                        void detachPopupToWindow({
                          popupId: pid,
                          pageId: activePage?.id ?? null,
                          subject,
                          subjectLabel,
                          filter,
                          dbPath: activeDbPath,
                          zoom: zoomMode,
                          onNotify,
                        });
                      }
                    }}
                  >
                    <ExternalLink size={12} />
                    <span>{tr('В окно', 'Pop out')}</span>
                  </button>
                ) : null}

                <button
                  type="button"
                  className="pd-btn xs"
                  disabled={openingEditor || activePopupId == null}
                  title={tr('Открыть визуальный редактор попапа', 'Open visual popup editor')}
                  onClick={() => {
                    if (activePopupId != null) void openEditPopup(activePopupId);
                  }}
                >
                  <Pencil size={12} />
                  <span>{tr('Редактировать', 'Edit')}</span>
                </button>

                {!IS_OFFLINE_BUILD && !isOfflineEdition() ? (
                  <button
                    type="button"
                    className="pd-btn xs"
                    title={tr('Открыть каталог бесплатных попапов сообщества', 'Browse free community popup catalog')}
                    onClick={() => {
                      setPopupPickerOpen(false);
                      setZoomMenuOpen(false);
                      setMoreMenuOpen(false);
                      setTabSearchOpen(false);
                      setCatalogMode('browse');
                      setCatalogOpen(true);
                    }}
                  >
                    <Store size={12} />
                    <span>{tr('Каталог', 'Catalog')}</span>
                  </button>
                ) : null}

                <button
                  type="button"
                  className="pd-btn xs"
                  title={tr('Создать или отредактировать стат', 'Create or edit a custom stat')}
                  onClick={() => {
                    setPopupPickerOpen(false);
                    setZoomMenuOpen(false);
                    setMoreMenuOpen(false);
                    setTabSearchOpen(false);
                    setStatBuilderOpen(true);
                  }}
                >
                  <Plus size={12} />
                  <span>{tr('Стат', 'Stat')}</span>
                </button>

                <div className="pd-popover-anchor" ref={moreMenuRef}>
                  <button
                    type="button"
                    className={`pd-btn xs icon-only ${moreMenuOpen ? 'active' : 'ghost'}`}
                    aria-expanded={moreMenuOpen}
                    aria-label={tr('Дополнительные действия', 'More actions')}
                    title={tr('Выборка в ячейках, редактор, новый стат, экспорт', 'Sample sizes, editor, new stat, exports')}
                    onClick={() => {
                      setMoreMenuOpen((v) => !v);
                      setConfirmDeletePopupId(null);
                      setPopupPickerOpen(false);
                      setZoomMenuOpen(false);
                      setTabSearchOpen(false);
                    }}
                  >
                    <MoreHorizontal size={15} />
                  </button>

                  <AnchoredPopover
                    open={moreMenuOpen}
                    anchorRef={moreMenuRef}
                    onClose={closeMoreMenu}
                    align="right"
                    className="pop-menu-popover"
                    ariaLabel={tr('Дополнительные действия', 'More actions')}
                  >
                    <button
                      type="button"
                      className="pop-menu-item"
                      onClick={() => openCreatePopup('blocks')}
                    >
                      <span className="pop-menu-item-left">
                        <Plus size={13} />
                        {tr('Новый попап…', 'New Popup…')}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="pop-menu-item"
                      disabled={activePopupId == null}
                      onClick={() => {
                        if (activePopupId != null) void handleDuplicatePopup(activePopupId);
                      }}
                    >
                      <span className="pop-menu-item-left">
                        <Copy size={13} />
                        {tr('Дублировать попап', 'Duplicate Popup')}
                      </span>
                    </button>
                    {activePopupId != null && confirmDeletePopupId === activePopupId ? (
                      <button
                        type="button"
                        className="pop-menu-item"
                        style={{ color: 'var(--a-allin)', fontWeight: 700 }}
                        onClick={() => void handleDeletePopup(activePopupId)}
                      >
                        <span className="pop-menu-item-left">
                          <Trash2 size={13} />
                          {tr('Подтвердить удаление', 'Confirm Delete')}
                        </span>
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="pop-menu-item"
                        disabled={activePopupId == null}
                        onClick={() => {
                          if (activePopupId != null) setConfirmDeletePopupId(activePopupId);
                        }}
                      >
                        <span className="pop-menu-item-left">
                          <Trash2 size={13} />
                          {tr('Удалить попап', 'Delete Popup')}
                        </span>
                      </button>
                    )}
                    <button
                      type="button"
                      className="pop-menu-item"
                      onClick={() => {
                        toggleSamples();
                        closeMoreMenu();
                      }}
                    >
                      <span>{tr('Показывать выборку (n)', 'Show sample size (n)')}</span>
                      {showSamples ? <Check size={13} style={{ color: 'var(--accent)' }} /> : null}
                    </button>
                    <div className="pop-menu-item" style={{ cursor: 'default' }}>
                      <span>{tr('Десятые в ячейках', 'Cell decimals')}</span>
                      <div
                        className="pd-seg sm"
                        role="group"
                        aria-label={tr('Десятые в ячейках', 'Cell decimals')}
                      >
                        {([0, 1] as const).map((dec) => (
                          <button
                            key={dec}
                            type="button"
                            data-testid={`popup-menu-decimals-${dec}`}
                            aria-pressed={popupDecimals === dec}
                            onClick={() => {
                              setPopupDecimalsState(dec);
                              writeStoredPopupDecimals(dec);
                            }}
                          >
                            {dec}
                          </button>
                        ))}
                      </div>
                    </div>
                    <button
                      type="button"
                      className="pop-menu-item"
                      disabled={exporting || activePopupId == null}
                      onClick={() => void handleExportXlsx()}
                    >
                      <span className="pop-menu-item-left">
                        <FileSpreadsheet size={13} />
                        {exporting ? tr('Экспорт...', 'Exporting...') : tr('Экспорт .xlsx', 'Export .xlsx')}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="pop-menu-item"
                      disabled={exporting || activePopupId == null}
                      onClick={() => void handleExportPopupPack()}
                    >
                      <span className="pop-menu-item-left">
                        <Download size={13} />
                        {tr('Экспорт попапа (.pdpack.json)', 'Export Popup (.pdpack.json)')}
                      </span>
                    </button>
                    {!IS_OFFLINE_BUILD && !isOfflineEdition() ? (
                      <button
                        type="button"
                        className="pop-menu-item"
                        disabled={activePopupId == null}
                        onClick={() => {
                          closeMoreMenu();
                          setCatalogMode('publish');
                          setCatalogOpen(true);
                        }}
                      >
                        <span className="pop-menu-item-left">
                          <Upload size={13} />
                          {tr('Опубликовать в каталог…', 'Publish to Catalog…')}
                        </span>
                      </button>
                    ) : null}
                    {onOpenSettings ? (
                      <button
                        type="button"
                        className="pop-menu-item"
                        onClick={() => {
                          closeMoreMenu();
                          onOpenSettings();
                        }}
                      >
                        <span className="pop-menu-item-left">
                          <Settings size={13} />
                          {tr('Экспорт/импорт конфига…', 'Export / Import Config…')}
                        </span>
                      </button>
                    ) : null}
                  </AnchoredPopover>
                </div>
              </div>
            </div>
          ) : (
            <div className="pop-toolbar" style={{ minHeight: 38, visibility: 'hidden' }} aria-hidden="true" />
          )}

          {dbLoaded && totalHands === 0 && onOpenDatabase ? (
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 12,
                padding: '9px 14px',
                borderBottom: '1px solid var(--line)',
                background: 'var(--accent-soft)',
                flexWrap: 'wrap',
              }}
            >
              <span style={{ fontSize: 12.5, color: 'var(--text)' }}>
                {activeDbPath
                  ? tr(
                      'В базе 0 рук. Импортируйте раздачи во вкладке «Базы».',
                      'Database is empty (0 hands). Import hands in Databases.'
                    )
                  : tr(
                      'База не открыта. Создайте или выберите базу .pddb во вкладке «Базы».',
                      'No database open. Create or open a .pddb database in Databases.'
                    )}
              </span>
              <button type="button" className="pd-btn sm gold" onClick={onOpenDatabase}>
                {activeDbPath ? <Upload size={13} /> : <Plus size={13} />}
                {activeDbPath
                  ? tr('Загрузить руки', 'Import Hands')
                  : tr('Создать / открыть базу', 'Create / Open DB')}
              </button>
            </div>
          ) : !evaluating && evalMeta && evalMeta.totalHands === 0 && (totalHands ?? 0) > 0 ? (
            <div
              role="status"
              style={{
                display: 'flex',
                alignItems: 'center',
                gap: 8,
                padding: '6px 12px',
                borderBottom: '1px solid var(--line)',
                background: 'var(--accent-soft)',
                fontSize: 12,
                color: 'var(--dim)',
                flexWrap: 'wrap',
              }}
            >
              <b style={{ color: 'var(--accent)' }}>
                {tr('0 рук по текущим фильтрам', '0 hands match current filters')}
              </b>
              <span>
                {tr(
                  `Всего в базе: ${fmtInt(totalHands ?? 0)} — смените формат, игру или субъект сверху.`,
                  `Total in DB: ${fmtInt(totalHands ?? 0)} — switch format, game, or subject above.`
                )}
              </span>
            </div>
          ) : null}

          <div
            className={`pop-h2n-shell${isH2nNative ? ' h2n-native' : ''} placement-${rootTabPlacement}`}
          >
            {popupDetail && rootTabPlacement === 'left_top' ? (
              <nav
                className="pop-h2n-rail"
                aria-label={tr('Разделы попапа', 'Popup sections')}
              >
                {pageTree.roots.map((node) => {
                  const isActive = activeChain[0]?.key === node.key;
                  const hasDivider = tabDividerSet.has(node.key);
                  return (
                    <React.Fragment key={node.key}>
                      {hasDivider ? <div className="pop-h2n-rail-divider" aria-hidden="true" /> : null}
                      <button
                        type="button"
                        className="pop-h2n-rail-tab"
                        aria-current={isActive ? 'true' : undefined}
                        onClick={() => activateTabNode(node)}
                        title={node.label}
                      >
                        <span className="pop-h2n-rail-label">{node.label}</span>
                      </button>
                    </React.Fragment>
                  );
                })}
              </nav>
            ) : null}

            {popupDetail && rootTabPlacement === 'top_left' ? (
              <nav
                className="pop-h2n-subbar root-bar"
                aria-label={tr('Вкладки попапа', 'Popup tabs')}
              >
                {pageTree.roots.map((node) => {
                  const isActive = activeChain[0]?.key === node.key;
                  return (
                    <button
                      key={node.key}
                      type="button"
                      className="pop-h2n-subtab"
                      aria-current={isActive ? 'true' : undefined}
                      onClick={() => activateTabNode(node)}
                      title={node.label}
                    >
                      {node.label}
                    </button>
                  );
                })}
              </nav>
            ) : !popupDetail && (activePopupSummary?.page_count ?? 0) > 1 ? (
              <div className="pop-h2n-subbar root-bar" style={{ visibility: 'hidden' }} aria-hidden="true" />
            ) : null}

            <div
              key={!popupsLoaded ? 'pop-body-list-loading' : `pop-body-${rootTabPlacement}`}
              className="pop-h2n-body"
            >
              {popupDetail &&
                subTabLevels.map((lvl, idx) => (
                  <nav
                    key={lvl.parentKey}
                    className={`pop-h2n-subbar${idx > 0 ? ' nested-level' : ''}`}
                    aria-label={tr('Подразделы вкладки', 'Tab sub-pages')}
                  >
                    {lvl.items.map((item) => (
                      <button
                        key={item.key}
                        type="button"
                        className="pop-h2n-subtab"
                        aria-current={item.active ? 'true' : undefined}
                        onClick={item.onSelect}
                        title={item.label}
                      >
                        {item.label}
                      </button>
                    ))}
                  </nav>
                ))}

              <div
                className={`pop-canvas-scroll${isH2nNative ? ' h2n-native' : ''} ${inspected ? 'has-inspector' : ''}`}
                ref={canvasScrollRef}
                style={
                  isH2nNative && activePage?.background
                    ? { background: activePage.background }
                    : undefined
                }
              >
                {!popupsLoaded ? (
                  <div key="pop-loading-list" className="pd-empty" style={{ margin: 'auto' }}>
                    {tr('Загрузка попапов...', 'Loading popups...')}
                  </div>
                ) : popupLoadError && popups.length === 0 ? (
                  <div key="pop-load-err" className="pop-canvas-empty">
                    <div style={{ color: 'var(--a-allin)', fontSize: 13 }}>{popupLoadError}</div>
                    <button
                      type="button"
                      className="pd-btn sm gold"
                      onClick={() => {
                        authFailedRef.current = false;
                        setPopupLoadError(null);
                        void loadPopupList();
                      }}
                    >
                      <RotateCcw size={13} />
                      {tr('Повторить', 'Retry')}
                    </button>
                  </div>
                ) : popups.length === 0 ? (
                  <div key="pop-no-popups" className="pop-canvas-empty">
                    <div className="pop-canvas-empty-icon">
                      <LayoutGrid size={22} />
                    </div>
                    <h3>{tr('Попапы не подключены', 'No Popups Installed')}</h3>
                    <p>
                      {!IS_OFFLINE_BUILD && !isOfflineEdition()
                        ? tr(
                            'Подключите готовый попап из Каталога, импортируйте Hand2Note 3 Config / .pdpack.json или создайте свой. Демо-шаблон содержит 48 базовых статов.',
                            'Install a community popup from Catalog, import Hand2Note 3 Config / .pdpack.json, or build your own. Basic Demo contains 48 core stats.'
                          )
                        : tr(
                            'Импортируйте Hand2Note 3 Config / .pdpack.json или создайте свой. Демо-шаблон содержит 48 базовых статов.',
                            'Import Hand2Note 3 Config / .pdpack.json, or build your own. Basic Demo contains 48 core stats.'
                          )}
                    </p>
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, justifyContent: 'center' }}>
                      {!IS_OFFLINE_BUILD && !isOfflineEdition() ? (
                        <button
                          type="button"
                          className="pd-btn gold"
                          onClick={() => {
                            setCatalogMode('browse');
                            setCatalogOpen(true);
                          }}
                        >
                          <Store size={15} />
                          {tr('Каталог попапов', 'Popup Catalog')}
                        </button>
                      ) : null}
                      <button
                        type="button"
                        className="pd-btn"
                        onClick={() => openCreatePopup('blocks')}
                      >
                        <Plus size={15} />
                        {tr('Создать попап', 'Create Popup')}
                      </button>
                      <button
                        type="button"
                        className="pd-btn"
                        disabled={creatingStarter}
                        onClick={() => void handleInstallStarter()}
                      >
                        <Sparkles size={15} />
                        {creatingStarter
                          ? tr('Установка...', 'Installing...')
                          : tr('Установить базовый демо-шаблон (48 статов)', 'Install Basic Demo (48 stats)')}
                      </button>
                      <button
                        type="button"
                        className="pd-btn"
                        disabled={importingPack}
                        onClick={() => void handleImportPackFile()}
                      >
                        <Upload size={15} />
                        {tr('Импорт пакета (.pdpack.json)', 'Import Pack (.pdpack.json)')}
                      </button>
                      <button
                        type="button"
                        className="pd-btn ghost"
                        onClick={() => openImportModal(false)}
                      >
                        <FolderInput size={15} />
                        {tr('Подключить Hand2Note 3 Config', 'Connect Hand2Note 3 Config')}
                      </button>
                    </div>
                  </div>
                ) : !activePage || !pageCanvas ? (
                  <div key="pop-loading-layout" className="pd-empty" style={{ margin: 'auto' }}>
                    {tr('Загрузка макета попапа...', 'Loading popup layout...')}
                  </div>
                ) : (
                  <div
                    key="pop-sheet-sizer"
                    ref={sheetSizerRef}
                    className="pop-sheet-sizer"
                    style={{
                      width: `${frameOuterW}px`,
                      height: `${frameOuterH}px`,
                    }}
                  >
                    <div
                      ref={sheetFrameRef}
                      className={`pop-sheet-frame${isH2nNative ? ' h2n-native' : ''}`}
                      style={{
                        width: `${frameOuterW}px`,
                        minHeight: `${frameOuterH}px`,
                        background: activePage.background || (isH2nNative ? '#2c2c2c' : 'var(--surface-sheet)'),
                      }}
                    >
                      {pageCanvas.isMulti ? (
                        <div
                          className="pop-multi-canvas"
                          style={{
                            width: `${pageCanvas.naturalWidth}px`,
                            height: `${pageCanvas.naturalHeight}px`,
                          }}
                        >
                          {pageCanvas.panels.map((panel) => (
                            <div
                              key={panel.panelIdx}
                              className="pop-panel-box"
                              style={{
                                left: `${panel.x}px`,
                                top: `${panel.y}px`,
                                width: `${panel.grid.naturalWidth}px`,
                                height: `${panel.grid.naturalHeight}px`,
                              }}
                            >
                              <PopupSheetGrid
                                cells={panel.cells}
                                pageBackground={activePage.background}
                                grid={panel.grid}
                                isH2nNative={isH2nNative}
                                evaluatedCells={evaluatedCells}
                                evaluating={evaluating}
                                showSamples={showSamples}
                                popupDecimals={popupDecimals}
                                inspectedCellId={inspected?.cellId ?? null}
                                popupIdsSet={popupIdsSet}
                                onActivateCell={handleActivateCell}
                                onCellMouseEnter={handleCellMouseEnter}
                                onCellMouseMove={handleCellMouseMove}
                                onCellMouseLeave={handleCellMouseLeave}
                              />
                            </div>
                          ))}
                        </div>
                      ) : (
                        <PopupSheetGrid
                          cells={pageCanvas.panels[0].cells}
                          pageBackground={activePage.background}
                          grid={pageCanvas.panels[0].grid}
                          isH2nNative={isH2nNative}
                          evaluatedCells={evaluatedCells}
                          evaluating={evaluating}
                          showSamples={showSamples}
                          popupDecimals={popupDecimals}
                          inspectedCellId={inspected?.cellId ?? null}
                          popupIdsSet={popupIdsSet}
                          onActivateCell={handleActivateCell}
                          onCellMouseEnter={handleCellMouseEnter}
                          onCellMouseMove={handleCellMouseMove}
                          onCellMouseLeave={handleCellMouseLeave}
                        />
                      )}
                    </div>
                  </div>
                )}
              </div>
            </div>

            {popupDetail && rootTabPlacement === 'bottom_left' ? (
              <nav
                className="pop-h2n-subbar root-bar root-bottom"
                aria-label={tr('Вкладки попапа', 'Popup tabs')}
              >
                {pageTree.roots.map((node) => {
                  const isActive = activeChain[0]?.key === node.key;
                  return (
                    <button
                      key={node.key}
                      type="button"
                      className="pop-h2n-subtab"
                      aria-current={isActive ? 'true' : undefined}
                      onClick={() => activateTabNode(node)}
                      title={node.label}
                    >
                      {node.label}
                    </button>
                  );
                })}
              </nav>
            ) : null}
          </div>
            </>
          )}
        </section>

        {/* Floating Overlay 1-Click Cell Inspector with clickable backdrop (NEVER squeezes popup grid!) */}
        {visible && inspected ? (
          <>
            <div
              className="pop-inspector-backdrop"
              aria-hidden="true"
              onClick={() => setInspected(null)}
            />
            <div className={`pop-inspector-overlay${inspectorWide ? ' is-wide' : ''}`}>
              <CellInspectorDrawer
                key={inspected.cellId}
                visible={visible}
                dbPath={activeDbPath}
                dbKey={dbKey}
                popupId={activePopupId}
                sizingRev={sizingRev}
                subjectsRev={subjectsRev}
                statId={inspected.statId}
                statTitle={inspected.label}
                rawStatId={inspected.rawId}
                subject={subject}
                subjectLabel={subjectLabel}
                filter={filter}
                catalog={catalog}
                bulochkaStatus={bulochkaStatus}
                wide={inspectorWide}
                onToggleWide={toggleInspectorWide}
                onSendHandsToVychitka={onSendHandsToVychitka}
                onOpenExport={onOpenExport}
                onOpenStudySet={onOpenStudySet}
                onNotify={onNotify}
                onClose={() => setInspected(null)}
                onOpenHand={onOpenHand}
                starredMap={starredMap}
                starredFolders={starredFolders}
                onToggleStar={onToggleStar}
                onAssignStarFolder={onAssignStarFolder}
              />
            </div>
          </>
        ) : null}
      </div>

      {/* Hover Tooltip with human title & exact sample size n (smart edge flip!) */}
      {tooltip ? (() => {
        const tipW = 285;
        const tipH = 165;
        const left =
          tooltip.x + 14 + tipW > window.innerWidth - 8
            ? Math.max(8, tooltip.x - tipW - 14)
            : Math.max(8, tooltip.x + 14);
        const top =
          tooltip.y + 14 + tipH > window.innerHeight - 8
            ? Math.max(8, tooltip.y - tipH - 10)
            : Math.max(8, tooltip.y + 14);
        return (
        <div
          ref={tooltipElRef}
          className="pop-tooltip"
          style={{ left, top }}
        >
          <div className="pop-tooltip-title">{tooltip.title}</div>
          <div className="pop-tooltip-row">
            <span>{tr('Значение', 'Value')}</span>
            <b>{formatStatDisplay(tooltip.ev.display, 1)}</b>
          </div>
          <div className="pop-tooltip-row">
            <span>{tr('Выборка (n)', 'Sample (n)')}</span>
            <b>
              {fmtInt(tooltip.ev.actions)} / {fmtInt(tooltip.ev.opps)}
            </b>
          </div>
          <div className="pop-tooltip-row">
            <span>{tr('EV от решения', 'Decision EV')}</span>
            <b>{fmtSignedBb(tooltip.ev.ev_from_node_bb_per_action, 2)}</b>
          </div>
          {tooltip.ev.opps > 0 && tooltip.ev.opps < Math.max(10, tooltip.ev.min_sample || 0) ? (
            <div style={{ fontSize: 11, color: 'var(--warn)', marginTop: 2 }}>
              {tr(
                `Малая выборка: n = ${fmtInt(tooltip.ev.opps)} (меньше ${Math.max(10, tooltip.ev.min_sample || 0)})`,
                `Low sample: n = ${fmtInt(tooltip.ev.opps)} (under ${Math.max(10, tooltip.ev.min_sample || 0)})`
              )}
            </div>
          ) : null}
        </div>
        );
      })() : null}

      {/* H2N3 Config Importer Modal */}
      <H2nImportModal
        open={importOpen}
        defaultConfigPath={h2nConfigPath}
        autoScan={importAutoScan}
        existingPopupNames={popups.map((p) => p.name)}
        onChangeH2nConfigPath={onChangeH2nConfigPath}
        onClose={() => setImportOpen(false)}
        onImported={(firstId) => {
          void loadPopupList(firstId);
        }}
        onNotify={onNotify}
      />

      {/* Popup Name Conflict Resolution Modal (.pdpack.json) */}
      <PopupConflictModal
        open={pendingPackConflict != null}
        conflicts={pendingPackConflict?.conflicts ?? []}
        customStatConflicts={pendingPackConflict?.customStatConflicts ?? []}
        presetConflicts={pendingPackConflict?.presetConflicts ?? []}
        aliasConflicts={pendingPackConflict?.aliasConflicts ?? []}
        sizingBucketsConflict={pendingPackConflict?.sizingBucketsConflict ?? false}
        busy={importingPack}
        onChoose={(policy) => {
          if (pendingPackConflict) {
            void executeImportPackFile(pendingPackConflict.filePath, policy);
          }
        }}
        onCancel={() => setPendingPackConflict(null)}
      />

      {/* Free Community Popup Catalog Modal */}
      {!IS_OFFLINE_BUILD && !isOfflineEdition() ? (
        <PopupCatalogModal
          open={catalogOpen}
          initialMode={catalogMode}
          initialPublishPopupId={activePopupId}
          localPopups={popups}
          activePopupId={activePopupId}
          bulochkaStatus={bulochkaStatus}
          onOpenSettings={onOpenSettings}
          onClose={() => setCatalogOpen(false)}
          onInstalled={(installedId) => {
            void loadPopupList(installedId).then(() => {
              setLocalPopupRev((v) => v + 1);
            });
            onCatalogChanged?.();
            setCatalogOpen(false);
          }}
          onOpenInstalledPopup={(pid) => {
            setActivePopupId(pid);
            setCatalogOpen(false);
          }}
          onNotify={onNotify}
        />
      ) : null}

      {/* Clean Modal Stat Builder (tucked inside ⋯ menu!) */}
      <Modal
        open={statBuilderOpen}
        onClose={() => setStatBuilderOpen(false)}
        closeOnBackdrop={false}
        size="xl"
        noBodyPadding
        title={tr('Конструктор статов', 'Stat Builder')}
      >
        <StatBuilderView
          subject={subject}
          filter={filter}
          catalog={catalog}
          numericFields={numericFields}
          popups={popups}
          activePopupId={activePopupId}
          activePopup={popupDetail}
          onOpenHand={onOpenHand}
          onNotify={onNotify}
          onCatalogChanged={onCatalogChanged}
          onStatSaved={handleStatSaved}
          onStatAddedToPopup={(popupId, pageId) => {
            void handleStatAddedToPopup(popupId, pageId);
          }}
        />
      </Modal>
    </>
  );
};
