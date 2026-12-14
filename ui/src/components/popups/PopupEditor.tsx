import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeft,
  ArrowRight,
  Check,
  Clipboard,
  Columns2,
  Copy,
  Eraser,
  FolderInput,
  Layers,
  LayoutGrid,
  Merge,
  Minus,
  Paintbrush,
  Palette,
  Pencil,
  Plus,
  Redo2,
  Rows2,
  Save,
  Scissors,
  Search,
  ShieldCheck,
  Sparkles,
  Split,
  Trash2,
  Type,
  Undo2,
  X,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  CustomStatDto,
  FilterSpec,
  HandPreviewItemDto,
  PopupCellStyle,
  PopupColorRange,
  PopupStatItemDto,
  PopupSummaryDto,
  PopupTabsPlacement,
  RawPopupCell,
  RawPopupLayout,
  RawPopupPage,
  RawPopupResponse,
  StatCatalogItem,
  SubjectSpec,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { StatBuilderView } from '../../views/StatBuilderView';
import { normalizeStatSearchQuery } from '../../utils/format';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import {
  applyStyleToRect,
  buildBlankPage,
  buildTemplatePopup,
  canMergeRect,
  cleanCellStyleForSave,
  clearRectCells,
  clonePageWithUniqueId,
  clonePopup,
  deleteGridCol,
  deleteGridRow,
  describeRawCellContent,
  EDITOR_COLOR_SWATCHES_BG,
  EDITOR_COLOR_SWATCHES_FG,
  EDITOR_STYLE_PRESETS,
  expandRectToMergedBounds,
  extractRangeClipboard,
  findCoveringCell,
  findFreeStatPairSlot,
  getPanelDimensions,
  insertGridCol,
  insertGridRow,
  insertSectionHeaderRow,
  insertStatPairAt,
  isCellStyleDefaultEmpty,
  loadEditorClipboard,
  makeTextCell,
  mergeRectCells,
  normalizeRect,
  pasteRangeClipboard,
  presetTrafficColorRanges,
  presetWinrateColorRanges,
  saveEditorClipboard,
  sectionInsertRow,
  splitCellAt,
  upsertCellAt,
  type CellCoord,
  type EditorRangeClipboard,
  type PopupTemplateKind,
} from './popupEditorGrid';

export type { PopupTemplateKind };

export interface PopupEditorProps {
  visible?: boolean;
  mode: 'create' | 'edit';
  popupId?: number | null;
  popups?: PopupSummaryDto[];
  initialRaw?: RawPopupResponse | null;
  initialTemplate?: PopupTemplateKind;
  catalog: StatCatalogItem[];
  numericFields: string[];
  subject: SubjectSpec;
  filter: FilterSpec | null;
  onOpenHand: (
    handUid: number,
    handList: number[],
    previews?: HandPreviewItemDto[],
    targetPlayerId?: number | null
  ) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
  onCatalogChanged?: () => void;
  onSaved: (saved: PopupSummaryDto, saveAndOpen: boolean) => void;
  onClose: () => void;
}

function normalizeHexColor(raw: string | undefined | null, fallback: string): string {
  if (!raw) return fallback;
  const s = raw.trim();
  if (/^#[0-9a-fA-F]{6}$/.test(s)) return s;
  const m3 = /^#([0-9a-fA-F]{3})$/.exec(s);
  if (m3) {
    const [r, g, b] = m3[1].split('');
    return `#${r}${r}${g}${g}${b}${b}`;
  }
  const mRgb = /^rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)/i.exec(s);
  if (mRgb) {
    const toHex = (n: string) =>
      Math.max(0, Math.min(255, Number(n)))
        .toString(16)
        .padStart(2, '0');
    return `#${toHex(mRgb[1])}${toHex(mRgb[2])}${toHex(mRgb[3])}`;
  }
  return fallback;
}

const MAX_UNDO_STEPS = 50;

function sanitizePopupForSave(layout: RawPopupLayout, fallbackTabPrefix = 'Tab'): RawPopupLayout {
  const next = clonePopup(layout);
  next.name = next.name.trim();
  next.pages = next.pages.map((page, idx) => {
    const cleanedCells: RawPopupCell[] = [];
    for (const c of page.cells) {
      if (c.content.kind === 'empty' && isCellStyleDefaultEmpty(c.style)) continue;
      cleanedCells.push({
        ...c,
        panel_idx: c.panel_idx ?? 0,
        row_span: Math.max(1, c.row_span || 1),
        col_span: Math.max(1, c.col_span || 1),
        style: cleanCellStyleForSave(c.style ?? {}),
      });
    }
    let maxRows = Math.max(1, page.rows);
    let maxCols = Math.max(1, page.cols);
    for (const c of cleanedCells) {
      maxRows = Math.max(maxRows, c.row + c.row_span);
      maxCols = Math.max(maxCols, c.col + c.col_span);
    }
    return {
      ...page,
      id: page.id.trim() || `page_${idx + 1}`,
      title: page.title.trim() || `${fallbackTabPrefix} ${idx + 1}`,
      path: page.path.trim() || page.title.trim() || `${fallbackTabPrefix} ${idx + 1}`,
      tab_id: page.tab_id || idx + 1,
      rows: maxRows,
      cols: maxCols,
      cells: cleanedCells,
    };
  });
  return next;
}

function defaultMetricLabel(metric: string | null | undefined, evCaseLabel = 'EV/case'): string {
  switch (metric) {
    case 'bb_per_100':
      return 'bb/100';
    case 'ev_bb_per_100':
      return 'EV bb/100';
    case 'ev_bb_per_case':
      return evCaseLabel;
    case 'count':
      return 'cnt';
    case 'raw_number':
      return 'raw';
    default:
      return '%';
  }
}

export const PopupEditor: React.FC<PopupEditorProps> = ({
  visible = true,
  mode,
  popupId = null,
  popups = [],
  initialRaw = null,
  initialTemplate = 'blocks',
  catalog,
  numericFields,
  subject,
  filter,
  onOpenHand,
  onNotify,
  onCatalogChanged,
  onSaved,
  onClose,
}) => {
  const { lang, tr } = useI18n();

  const tabsPlacementOptions = useMemo<Array<{ value: PopupTabsPlacement; label: string }>>(
    () => [
      { value: 'top_left', label: tr('Вкладки сверху', 'Tabs Top') },
      { value: 'left_top', label: tr('Вкладки слева', 'Tabs Left') },
      { value: 'bottom_left', label: tr('Вкладки снизу', 'Tabs Bottom') },
    ],
    [tr]
  );

  const metricOptions = useMemo<Array<{ value: string; label: string }>>(
    () => [
      { value: '', label: tr('Авто (% / по стату)', 'Auto (% / by stat)') },
      { value: 'bb_per_100', label: 'bb/100' },
      { value: 'ev_bb_per_100', label: 'EV bb/100' },
      { value: 'ev_bb_per_case', label: tr('EV bb / случай', 'EV bb / case') },
      { value: 'count', label: tr('Количество (Count)', 'Count') },
      { value: 'raw_number', label: tr('Число (Raw)', 'Raw Number') },
    ],
    [tr]
  );

  const decimalsOptions = useMemo<Array<{ value: string; label: string }>>(
    () => [
      { value: '', label: tr('Авто', 'Auto') },
      { value: '0', label: tr('0 знаков', '0 decimals') },
      { value: '1', label: tr('1 знак', '1 decimal') },
      { value: '2', label: tr('2 знака', '2 decimals') },
    ],
    [tr]
  );

  const textKindOptions = useMemo<Array<{ value: 'plain' | 'nickname' | 'cash_win_rate'; label: string }>>(
    () => [
      { value: 'plain', label: tr('Обычный текст', 'Plain text') },
      { value: 'nickname', label: tr('Имя игрока', 'Player name') },
      { value: 'cash_win_rate', label: tr('Винрейт (bb/100)', 'Winrate (bb/100)') },
    ],
    [tr]
  );

  const initialLayout = useMemo<RawPopupLayout>(() => {
    if (initialRaw?.popup) {
      const cloned = clonePopup(initialRaw.popup);
      if (!cloned.pages || cloned.pages.length === 0) {
        cloned.pages = [buildBlankPage(1, tr('Вкладка 1', 'Tab 1'), 8, 6)];
      }
      return cloned;
    }
    return buildTemplatePopup(initialTemplate, undefined, lang);
    // lang/tr are read when the layout is first built; a language switch must not reset the draft.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initialRaw, initialTemplate]);

  const [savedPopupId, setSavedPopupId] = useState<number | null>(
    mode === 'edit' ? (initialRaw?.popup_id ?? popupId ?? null) : null
  );
  const [templateKind, setTemplateKind] = useState<PopupTemplateKind>(initialTemplate);
  const [history, setHistory] = useState<RawPopupLayout[]>(() => [initialLayout]);
  const [historyIdx, setHistoryIdx] = useState(0);
  const historyRef = useRef<RawPopupLayout[]>([initialLayout]);
  const historyIdxRef = useRef<number>(0);
  const [baselineJson, setBaselineJson] = useState(() => JSON.stringify(initialLayout));

  const draft = history[historyIdx] ?? initialLayout;
  const isDirty = useMemo(() => JSON.stringify(draft) !== baselineJson, [draft, baselineJson]);
  const hasEmbeddedH2nDefs = Boolean(initialRaw?.has_embedded_h2n_defs);

  const [activePageIdx, setActivePageIdx] = useState(0);
  const [activePanelIdx, setActivePanelIdx] = useState(0);
  const [selAnchor, setSelAnchor] = useState<CellCoord>({ row: 0, col: 0 });
  const [selFocus, setSelFocus] = useState<CellCoord>({ row: 0, col: 0 });
  const [rangeClipboard, setRangeClipboard] = useState<EditorRangeClipboard | null>(() =>
    loadEditorClipboard()
  );
  const [h2nSourcePopupIds, setH2nSourcePopupIds] = useState<number[]>([]);
  const draggingGridRef = useRef(false);

  const [tabFilter, setTabFilter] = useState('');
  const [dragTabIdx, setDragTabIdx] = useState<number | null>(null);
  const [dragOverTabIdx, setDragOverTabIdx] = useState<number | null>(null);
  const [confirmDeleteTabIdx, setConfirmDeleteTabIdx] = useState<number | null>(null);
  const tabTitleInputRef = useRef<HTMLInputElement | null>(null);

  const [importModalOpen, setImportModalOpen] = useState(false);
  const [importSourceId, setImportSourceId] = useState<number | null>(null);
  const [importSourceRaw, setImportSourceRaw] = useState<RawPopupResponse | null>(null);
  const [importLoading, setImportLoading] = useState(false);
  const [importTabSearch, setImportTabSearch] = useState('');
  const [importCheckedIndices, setImportCheckedIndices] = useState<Set<number>>(() => new Set());
  const onNotifyRef = useRef(onNotify);
  const trRef = useRef(tr);
  onNotifyRef.current = onNotify;
  trRef.current = tr;

  const [saving, setSaving] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [confirmDiscardOpen, setConfirmDiscardOpen] = useState(false);

  // Stat pickers state
  const [customStats, setCustomStats] = useState<CustomStatDto[]>([]);
  const [statSearch, setStatSearch] = useState('');
  const [popupStats, setPopupStats] = useState<PopupStatItemDto[]>([]);
  const [globalPopupStats, setGlobalPopupStats] = useState<PopupStatItemDto[]>([]);
  const [loadingPopupStats, setLoadingPopupStats] = useState(false);

  // Embedded StatBuilder Modal state
  const [statModal, setStatModal] = useState<{
    open: boolean;
    editStatId: string | null;
  }>({ open: false, editStatId: null });

  const containerRef = useRef<HTMLDivElement | null>(null);

  const trackSourcePopupId = useCallback((pid: number | null | undefined) => {
    if (pid == null || pid <= 0) return;
    setH2nSourcePopupIds((prev) => (prev.includes(pid) ? prev : [...prev, pid]));
  }, []);

  // Re-initialize when opening a different popup
  useEffect(() => {
    setSavedPopupId(mode === 'edit' ? (initialRaw?.popup_id ?? popupId ?? null) : null);
    const nextHist = [initialLayout];
    historyRef.current = nextHist;
    historyIdxRef.current = 0;
    setHistory(nextHist);
    setHistoryIdx(0);
    setBaselineJson(JSON.stringify(initialLayout));
    setActivePageIdx(0);
    const firstPanel = initialLayout.pages[0]?.panels?.[0]?.panel_idx ?? 0;
    setActivePanelIdx(firstPanel);
    setSelAnchor({ row: 0, col: 0 });
    setSelFocus({ row: 0, col: 0 });
    setConfirmDiscardOpen(false);
    setErrorMsg(null);
    setH2nSourcePopupIds([]);
    setTabFilter('');
    setConfirmDeleteTabIdx(null);
    setImportModalOpen(false);
  }, [initialLayout, mode, popupId, initialRaw?.popup_id]);

  // Terminate grid drag selection reliably even if mouse releases outside canvas
  useEffect(() => {
    const stopDrag = () => {
      draggingGridRef.current = false;
    };
    window.addEventListener('mouseup', stopDrag);
    window.addEventListener('blur', stopDrag);
    return () => {
      window.removeEventListener('mouseup', stopDrag);
      window.removeEventListener('blur', stopDrag);
    };
  }, []);

  // Sync shared range clipboard across popups/tabs when window regains focus or storage updates
  useEffect(() => {
    const syncClip = () => {
      const latest = loadEditorClipboard();
      if (latest) setRangeClipboard(latest);
    };
    window.addEventListener('focus', syncClip);
    window.addEventListener('storage', syncClip);
    return () => {
      window.removeEventListener('focus', syncClip);
      window.removeEventListener('storage', syncClip);
    };
  }, []);

  const loadCustomStats = useCallback(async () => {
    try {
      const res = await api.listCustomStats();
      setCustomStats(res.stats);
    } catch {
      // Non-fatal in editor; built-in catalog remains available
    }
  }, []);

  useEffect(() => {
    void loadCustomStats();
  }, [loadCustomStats]);

  // Debounced lookup of native H2N3/popup stats (active popup + cross-popup search)
  useEffect(() => {
    const qTrim = normalizeStatSearchQuery(statSearch);
    if (!savedPopupId && qTrim.length < 2) {
      setPopupStats([]);
      setGlobalPopupStats([]);
      return;
    }
    const ctrl = new AbortController();
    const timer = window.setTimeout(async () => {
      setLoadingPopupStats(true);
      try {
        const [localRes, globalRes] = await Promise.all([
          savedPopupId != null
            ? api.listPopupStats(
                savedPopupId,
                { q: qTrim || undefined, limit: 100 },
                ctrl.signal
              )
            : Promise.resolve(null),
          qTrim.length >= 2
            ? api.searchAllPopupStats(
                {
                  q: qTrim,
                  exclude_popup_id: savedPopupId ?? undefined,
                  limit: 60,
                },
                ctrl.signal
              )
            : Promise.resolve(null),
        ]);
        if (localRes) setPopupStats(localRes.stats);
        else setPopupStats([]);
        if (globalRes) setGlobalPopupStats(globalRes.stats);
        else setGlobalPopupStats([]);
      } catch {
        // Abort/transient errors ignored
      } finally {
        setLoadingPopupStats(false);
      }
    }, 180);
    return () => {
      window.clearTimeout(timer);
      ctrl.abort();
    };
  }, [savedPopupId, statSearch]);

  // Load selected source popup pages inside "Import Tabs from Popup" modal
  useEffect(() => {
    if (!importModalOpen || importSourceId == null) {
      setImportSourceRaw(null);
      return;
    }
    const ctrl = new AbortController();
    setImportLoading(true);
    setImportSourceRaw(null);
    setImportCheckedIndices(new Set());
    api
      .getPopupRaw(importSourceId, true, ctrl.signal)
      .then((res) => {
        if (ctrl.signal.aborted) return;
        setImportSourceRaw(res);
      })
      .catch((err: unknown) => {
        if (ctrl.signal.aborted) return;
        const msg =
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось загрузить вкладки', 'Failed to load popup tabs');
        onNotifyRef.current('bad', msg);
      })
      .finally(() => {
        if (!ctrl.signal.aborted) setImportLoading(false);
      });
    return () => ctrl.abort();
  }, [importModalOpen, importSourceId]);

  const lastCoalesceRef = useRef<{ key: string; ts: number } | null>(null);

  const commitDraft = useCallback(
    (
      updater: RawPopupLayout | ((prev: RawPopupLayout) => RawPopupLayout),
      coalesceKey?: string
    ) => {
      const prevHist = historyRef.current;
      const curIdx = historyIdxRef.current;
      const cur = prevHist[curIdx] ?? prevHist[prevHist.length - 1] ?? initialLayout;
      const nextRaw = typeof updater === 'function' ? updater(cur) : updater;
      const now = Date.now();
      const canCoalesce =
        Boolean(coalesceKey) &&
        lastCoalesceRef.current?.key === coalesceKey &&
        now - lastCoalesceRef.current!.ts < 800 &&
        curIdx === prevHist.length - 1 &&
        prevHist.length > 1;
      const sliced = canCoalesce ? prevHist.slice(0, curIdx) : prevHist.slice(0, curIdx + 1);
      const appended = [...sliced, nextRaw];
      const trimmed =
        appended.length > MAX_UNDO_STEPS
          ? appended.slice(appended.length - MAX_UNDO_STEPS)
          : appended;
      const nextIdx = trimmed.length - 1;
      lastCoalesceRef.current = coalesceKey ? { key: coalesceKey, ts: now } : null;
      historyRef.current = trimmed;
      historyIdxRef.current = nextIdx;
      setHistory(trimmed);
      setHistoryIdx(nextIdx);
      setErrorMsg(null);
    },
    [initialLayout]
  );

  const canUndo = historyIdx > 0;
  const canRedo = historyIdx < history.length - 1;

  const handleUndo = useCallback(() => {
    lastCoalesceRef.current = null;
    const nextIdx = Math.max(0, historyIdxRef.current - 1);
    historyIdxRef.current = nextIdx;
    setHistoryIdx(nextIdx);
  }, []);

  const handleRedo = useCallback(() => {
    lastCoalesceRef.current = null;
    const nextIdx = Math.min(historyRef.current.length - 1, historyIdxRef.current + 1);
    historyIdxRef.current = nextIdx;
    setHistoryIdx(nextIdx);
  }, []);

  const safePageIdx = Math.min(activePageIdx, Math.max(0, draft.pages.length - 1));
  const activePage = draft.pages[safePageIdx] ?? draft.pages[0];

  const effectivePanelIdx = useMemo(() => {
    const pList = activePage?.panels ?? [];
    if (pList.length === 0) return 0;
    if (pList.some((p) => p.panel_idx === activePanelIdx)) return activePanelIdx;
    return pList[0].panel_idx;
  }, [activePage, activePanelIdx]);

  const dims = useMemo(
    () => (activePage ? getPanelDimensions(activePage, effectivePanelIdx) : { rows: 1, cols: 1 }),
    [activePage, effectivePanelIdx]
  );

  const selRect = useMemo(() => {
    const boundedAnchor = {
      row: Math.min(selAnchor.row, Math.max(0, dims.rows - 1)),
      col: Math.min(selAnchor.col, Math.max(0, dims.cols - 1)),
    };
    const boundedFocus = {
      row: Math.min(selFocus.row, Math.max(0, dims.rows - 1)),
      col: Math.min(selFocus.col, Math.max(0, dims.cols - 1)),
    };
    return normalizeRect(boundedAnchor, boundedFocus);
  }, [selAnchor, selFocus, dims]);

  const selectedCoord = useMemo<CellCoord>(
    () => ({
      row: Math.min(selAnchor.row, Math.max(0, dims.rows - 1)),
      col: Math.min(selAnchor.col, Math.max(0, dims.cols - 1)),
    }),
    [selAnchor, dims]
  );

  const selectedHit = useMemo(
    () =>
      activePage
        ? findCoveringCell(activePage, effectivePanelIdx, selectedCoord.row, selectedCoord.col)
        : null,
    [activePage, effectivePanelIdx, selectedCoord]
  );

  const selectedCell = selectedHit?.cell ?? null;
  const activeCellRow = selectedCell ? selectedCell.row : selectedCoord.row;
  const activeCellCol = selectedCell ? selectedCell.col : selectedCoord.col;

  const canMerge = useMemo(
    () => (activePage ? canMergeRect(activePage, effectivePanelIdx, selRect) : false),
    [activePage, effectivePanelIdx, selRect]
  );

  const canSplit = Boolean(
    selectedCell && ((selectedCell.row_span || 1) > 1 || (selectedCell.col_span || 1) > 1)
  );

  const updateActivePage = useCallback(
    (fn: (page: RawPopupPage) => RawPopupPage, coalesceKey?: string) => {
      commitDraft((prev) => {
        const idx = Math.min(activePageIdx, Math.max(0, prev.pages.length - 1));
        const nextPages = prev.pages.map((p, i) => (i === idx ? fn(p) : p));
        return { ...prev, pages: nextPages };
      }, coalesceKey);
    },
    [activePageIdx, commitDraft]
  );

  const updateSelectedCell = useCallback(
    (fn: (existing: RawPopupCell | null) => RawPopupCell | null, coalesceKey?: string) => {
      updateActivePage(
        (page) => upsertCellAt(page, effectivePanelIdx, activeCellRow, activeCellCol, fn),
        coalesceKey
      );
    },
    [updateActivePage, effectivePanelIdx, activeCellRow, activeCellCol]
  );

  const handleCellKindSwitch = (targetKind: 'empty' | 'text' | 'bound_stat') => {
    if (targetKind === 'empty') {
      updateSelectedCell(() => null);
      return;
    }
    if (targetKind === 'text') {
      updateSelectedCell((prev) => {
        const prevText =
          prev?.content.kind === 'text'
            ? prev.content.text
            : prev?.label?.trim() || tr('Текст', 'Label');
        return {
          panel_idx: effectivePanelIdx,
          row: activeCellRow,
          col: activeCellCol,
          row_span: prev?.row_span ?? 1,
          col_span: prev?.col_span ?? 1,
          label: null,
          content: { kind: 'text', text: prevText, text_kind: 'plain' },
          style: prev?.style ?? EDITOR_STYLE_PRESETS.label(),
        };
      });
      return;
    }
    updateSelectedCell((prev) => {
      const existingKey =
        prev?.content.kind === 'bound_stat' ? prev.content.stat_key : 'VPIP';
      return {
        panel_idx: effectivePanelIdx,
        row: activeCellRow,
        col: activeCellCol,
        row_span: prev?.row_span ?? 1,
        col_span: prev?.col_span ?? 1,
        label: prev?.label?.trim() || existingKey,
        content: {
          kind: 'bound_stat',
          stat_key: existingKey,
          display: null,
          display_metric: null,
          ev_street: null,
          omit_unit: true,
        },
        style: prev?.style ?? EDITOR_STYLE_PRESETS.stat(),
      };
    });
  };

  const bindStatToSelectedCell = useCallback(
    (
      statKey: string,
      displayLabel?: string,
      defaultMetric?: string | null,
      autoLeftLabel = false,
      sourcePopupId?: number | null
    ) => {
      if (sourcePopupId != null && sourcePopupId !== savedPopupId) {
        trackSourcePopupId(sourcePopupId);
      }
      const cleanLabel = (displayLabel || statKey).trim() || statKey;
      updateActivePage((page) => {
        const oldHit = findCoveringCell(page, effectivePanelIdx, activeCellRow, activeCellCol);
        const oldStatKey =
          oldHit?.cell.content.kind === 'bound_stat' ? oldHit.cell.content.stat_key.trim() : '';
        const oldStatLabel =
          oldHit?.cell.content.kind === 'bound_stat'
            ? (oldHit.cell.label || oldStatKey).trim()
            : '';

        let next = upsertCellAt(page, effectivePanelIdx, activeCellRow, activeCellCol, (prev) => ({
          panel_idx: effectivePanelIdx,
          row: activeCellRow,
          col: activeCellCol,
          row_span: prev?.row_span ?? 1,
          col_span: prev?.col_span ?? 1,
          label: cleanLabel,
          content: {
            kind: 'bound_stat',
            stat_key: statKey,
            display: null,
            display_metric:
              defaultMetric !== undefined
                ? defaultMetric
                : prev?.content.kind === 'bound_stat'
                  ? prev.content.display_metric ?? null
                  : null,
            ev_street: null,
            omit_unit: true,
          },
          style: prev?.style ?? EDITOR_STYLE_PRESETS.stat(),
        }));
        if (activeCellCol > 0) {
          const leftHit = findCoveringCell(next, effectivePanelIdx, activeCellRow, activeCellCol - 1);
          if (leftHit?.cell.content.kind === 'text' && (oldStatKey || oldStatLabel)) {
            const leftText = leftHit.cell.content.text.trim();
            if (leftText === oldStatLabel || leftText === oldStatKey) {
              next = upsertCellAt(next, effectivePanelIdx, activeCellRow, activeCellCol - 1, (prev) =>
                prev && prev.content.kind === 'text'
                  ? { ...prev, content: { ...prev.content, text: cleanLabel } }
                  : makeTextCell(activeCellRow, activeCellCol - 1, cleanLabel, {
                      panelIdx: effectivePanelIdx,
                      style: EDITOR_STYLE_PRESETS.label(),
                    })
              );
            }
          } else if (autoLeftLabel && (!leftHit || leftHit.cell.content.kind === 'empty')) {
            next = upsertCellAt(next, effectivePanelIdx, activeCellRow, activeCellCol - 1, () =>
              makeTextCell(activeCellRow, activeCellCol - 1, cleanLabel, {
                panelIdx: effectivePanelIdx,
                style: EDITOR_STYLE_PRESETS.label(),
              })
            );
          }
        }
      return next;
      });
    },
    [
      updateActivePage,
      effectivePanelIdx,
      activeCellRow,
      activeCellCol,
      savedPopupId,
      trackSourcePopupId,
    ]
  );

  // Fill left cell automatically with text label
  const handleAutoLabelLeft = () => {
    if (activeCellCol <= 0) return;
    const textVal =
      (selectedCell?.label?.trim() ||
        (selectedCell?.content.kind === 'bound_stat' ? selectedCell.content.stat_key : '')) ||
      tr('Стат', 'Stat');
    updateActivePage((page) =>
      upsertCellAt(page, effectivePanelIdx, activeCellRow, activeCellCol - 1, (prev) => ({
        panel_idx: effectivePanelIdx,
        row: activeCellRow,
        col: activeCellCol - 1,
        row_span: prev?.row_span ?? 1,
        col_span: prev?.col_span ?? 1,
        label: null,
        content: { kind: 'text', text: textVal, text_kind: 'plain' },
        style: prev?.style ?? EDITOR_STYLE_PRESETS.label(),
      }))
    );
  };

  const handleCopyRange = useCallback(() => {
    if (!activePage) return;
    const clip = extractRangeClipboard(
      activePage,
      effectivePanelIdx,
      selRect,
      savedPopupId,
      draft.name
    );
    saveEditorClipboard(clip);
    setRangeClipboard(clip);
    onNotify(
      'info',
      clip.width === 1 && clip.height === 1
        ? tr('Ячейка скопирована', 'Cell copied')
        : tr(
            `Скопирован диапазон ${clip.height}×${clip.width}`,
            `Copied ${clip.height}×${clip.width} range`
          )
    );
  }, [activePage, effectivePanelIdx, selRect, savedPopupId, draft.name, onNotify, tr]);

  const handleCutRange = useCallback(() => {
    if (!activePage) return;
    const clip = extractRangeClipboard(
      activePage,
      effectivePanelIdx,
      selRect,
      savedPopupId,
      draft.name
    );
    saveEditorClipboard(clip);
    setRangeClipboard(clip);
    updateActivePage((page) => clearRectCells(page, effectivePanelIdx, selRect));
    onNotify(
      'info',
      clip.width === 1 && clip.height === 1
        ? tr('Ячейка вырезана', 'Cell cut')
        : tr(
            `Вырезан диапазон ${clip.height}×${clip.width}`,
            `Cut ${clip.height}×${clip.width} range`
          )
    );
  }, [activePage, effectivePanelIdx, selRect, savedPopupId, draft.name, updateActivePage, onNotify, tr]);

  const handlePasteRange = useCallback(
    (styleOnly = false) => {
      const clip = loadEditorClipboard() ?? rangeClipboard;
      if (!clip) return;
      if (clip.sourcePopupId != null && clip.sourcePopupId !== savedPopupId) {
        trackSourcePopupId(clip.sourcePopupId);
      }
      const pasteBounds = activePage
        ? expandRectToMergedBounds(activePage, effectivePanelIdx, selRect)
        : selRect;
      const pasteRow = pasteBounds.r0;
      const pasteCol = pasteBounds.c0;
      updateActivePage((page) =>
        pasteRangeClipboard(page, effectivePanelIdx, pasteRow, pasteCol, clip, {
          styleOnly,
        })
      );
      setSelAnchor({ row: pasteRow, col: pasteCol });
      setSelFocus({
        row: Math.min(199, pasteRow + Math.max(0, clip.height - 1)),
        col: Math.min(199, pasteCol + Math.max(0, clip.width - 1)),
      });
      onNotify(
        'info',
        styleOnly
          ? tr('Стиль диапазона вставлен', 'Range style pasted')
          : clip.width === 1 && clip.height === 1
            ? tr('Ячейка вставлена', 'Cell pasted')
            : tr(
                `Вставлен диапазон ${clip.height}×${clip.width}`,
                `Pasted ${clip.height}×${clip.width} range`
              )
      );
    },
    [
      rangeClipboard,
      savedPopupId,
      trackSourcePopupId,
      activePage,
      effectivePanelIdx,
      selRect,
      updateActivePage,
      onNotify,
      tr,
    ]
  );

  const handleClearRange = useCallback(() => {
    updateActivePage((page) => clearRectCells(page, effectivePanelIdx, selRect));
  }, [updateActivePage, effectivePanelIdx, selRect]);

  // Keyboard shortcuts (e.code for RU + EN layout parity; ignored when typing in inputs/modals)
  useEffect(() => {
    if (!visible) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (statModal.open || importModalOpen) return;
      if (document.querySelector('.pd-modal-backdrop')) return;
      const target = e.target as HTMLElement | null;
      if (target?.closest?.('[role="combobox"], [role="listbox"], .pd-select-menu')) return;
      const tag = target?.tagName ?? '';
      const inInput =
        tag === 'INPUT' ||
        tag === 'TEXTAREA' ||
        tag === 'SELECT' ||
        Boolean(target?.isContentEditable);

      if ((e.ctrlKey || e.metaKey) && !inInput) {
        if (e.code === 'KeyZ' && !e.shiftKey) {
          e.preventDefault();
          handleUndo();
          return;
        }
        if (e.code === 'KeyY' || (e.code === 'KeyZ' && e.shiftKey)) {
          e.preventDefault();
          handleRedo();
          return;
        }
        if (e.code === 'KeyC') {
          e.preventDefault();
          handleCopyRange();
          return;
        }
        if (e.code === 'KeyX') {
          e.preventDefault();
          handleCutRange();
          return;
        }
        if (e.code === 'KeyV') {
          e.preventDefault();
          handlePasteRange(e.shiftKey);
          return;
        }
      }

      if (inInput) return;

      if (e.key === 'Delete' || e.key === 'Backspace') {
        e.preventDefault();
        handleClearRange();
        return;
      }

      const delta: Record<string, [number, number]> = {
        ArrowUp: [-1, 0],
        ArrowDown: [1, 0],
        ArrowLeft: [0, -1],
        ArrowRight: [0, 1],
      };
      if (delta[e.key]) {
        e.preventDefault();
        const [dr, dc] = delta[e.key];
        const base = e.shiftKey
          ? {
              row: Math.min(selFocus.row, Math.max(0, dims.rows - 1)),
              col: Math.min(selFocus.col, Math.max(0, dims.cols - 1)),
            }
          : selectedCoord;
        const nextRow = Math.max(0, Math.min(dims.rows - 1, base.row + dr));
        const nextCol = Math.max(0, Math.min(dims.cols - 1, base.col + dc));
        if (e.shiftKey) {
          setSelFocus({ row: nextRow, col: nextCol });
        } else {
          setSelAnchor({ row: nextRow, col: nextCol });
          setSelFocus({ row: nextRow, col: nextCol });
        }
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [
    visible,
    statModal.open,
    importModalOpen,
    handleUndo,
    handleRedo,
    handleCopyRange,
    handleCutRange,
    handlePasteRange,
    handleClearRange,
    dims,
    selectedCoord,
    selFocus,
  ]);

  // Tab CRUD
  const handleAddPage = () => {
    const n = draft.pages.length + 1;
    const newPage = buildBlankPage(n, `${tr('Вкладка', 'Tab')} ${n}`, 8, 6);
    commitDraft((prev) => ({
      ...prev,
      pages: [...prev.pages, newPage],
    }));
    setActivePageIdx(draft.pages.length);
    setActivePanelIdx(0);
    setSelAnchor({ row: 0, col: 0 });
    setSelFocus({ row: 0, col: 0 });
  };

  const handleDuplicatePage = () => {
    if (!activePage) return;
    const copy = JSON.parse(JSON.stringify(activePage)) as RawPopupPage;
    copy.id = `page_${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 6)}`;
    copy.title = `${activePage.title} (${tr('копия', 'copy')})`;
    copy.path = copy.title;
    copy.tab_id = draft.pages.length + 1;
    commitDraft((prev) => {
      const nextPages = [...prev.pages];
      nextPages.splice(safePageIdx + 1, 0, copy);
      return { ...prev, pages: nextPages };
    });
    setActivePageIdx(safePageIdx + 1);
  };

  const handleMovePage = (dir: -1 | 1) => {
    const target = safePageIdx + dir;
    if (target < 0 || target >= draft.pages.length) return;
    handleReorderPage(safePageIdx, target);
  };

  const handleReorderPage = (fromIdx: number | null, toIdx: number) => {
    if (fromIdx == null || fromIdx === toIdx) return;
    if (fromIdx < 0 || fromIdx >= draft.pages.length || toIdx < 0 || toIdx >= draft.pages.length) return;
    commitDraft((prev) => {
      const nextPages = [...prev.pages];
      const [moved] = nextPages.splice(fromIdx, 1);
      nextPages.splice(toIdx, 0, moved);
      return { ...prev, pages: nextPages };
    });
    if (safePageIdx === fromIdx) {
      setActivePageIdx(toIdx);
    } else if (fromIdx < safePageIdx && toIdx >= safePageIdx) {
      setActivePageIdx(Math.max(0, safePageIdx - 1));
    } else if (fromIdx > safePageIdx && toIdx <= safePageIdx) {
      setActivePageIdx(safePageIdx + 1);
    }
    setConfirmDeleteTabIdx(null);
  };

  const handleDeletePage = () => {
    if (draft.pages.length <= 1) return;
    const curCells = activePage?.cells?.length ?? 0;
    if (curCells > 0 && confirmDeleteTabIdx !== safePageIdx) {
      setConfirmDeleteTabIdx(safePageIdx);
      return;
    }
    setConfirmDeleteTabIdx(null);
    commitDraft((prev) => ({
      ...prev,
      pages: prev.pages.filter((_, i) => i !== safePageIdx),
    }));
    setActivePageIdx((idx) => Math.max(0, Math.min(idx, draft.pages.length - 2)));
  };

  const openImportTabsModal = () => {
    const preferred =
      popups.find((p) => p.popup_id !== savedPopupId) ?? popups[0] ?? null;
    setImportSourceId(preferred ? preferred.popup_id : null);
    setImportTabSearch('');
    setImportCheckedIndices(new Set());
    setImportModalOpen(true);
  };

  const handleConfirmImportTabs = () => {
    if (!importSourceRaw || importCheckedIndices.size === 0) return;
    const selectedPages = importSourceRaw.popup.pages.filter((_, idx) =>
      importCheckedIndices.has(idx)
    );
    if (selectedPages.length === 0) return;
    const existingIds = new Set(draft.pages.map((p) => p.id));
    let nextTabNum = draft.pages.length + 1;
    const clonedPages = selectedPages.map((pg) => {
      const cp = clonePageWithUniqueId(pg, existingIds, nextTabNum);
      nextTabNum += 1;
      return cp;
    });
    const firstNewIdx = draft.pages.length;
    commitDraft((prev) => ({
      ...prev,
      pages: [...prev.pages, ...clonedPages],
    }));
    if (importSourceRaw.popup_id !== savedPopupId) {
      trackSourcePopupId(importSourceRaw.popup_id);
    }
    setActivePageIdx(firstNewIdx);
    setActivePanelIdx(clonedPages[0]?.panels?.[0]?.panel_idx ?? 0);
    setSelAnchor({ row: 0, col: 0 });
    setSelFocus({ row: 0, col: 0 });
    setConfirmDeleteTabIdx(null);
    setImportModalOpen(false);
    onNotify(
      'good',
      tr(
        `Импортировано вкладок: ${clonedPages.length}`,
        `Imported ${clonedPages.length} tab(s)`
      )
    );
  };

  // Searchable grouped stat picker
  const customStatIdSet = useMemo(
    () => new Set(customStats.map((s) => s.stat_id.toUpperCase())),
    [customStats]
  );

  const filteredStatGroups = useMemo(() => {
    const q = normalizeStatSearchQuery(statSearch);
    const exactIdScore = (id: string): number => {
      if (!q) return 0;
      const lo = id.toLowerCase();
      const num = lo.replace(/^h2n_[ef]_/, '');
      if (lo === q || num === q || lo === `h2n_f_${q}` || lo === `h2n_e_${q}`) return 2;
      if (lo.startsWith(q) || num.startsWith(q)) return 1;
      return 0;
    };
    const customMatches = customStats
      .filter((s) => {
        if (!q) return true;
        const idLo = s.stat_id.toLowerCase();
        const num = idLo.replace(/^h2n_[ef]_/, '');
        return (
          idLo.includes(q) ||
          num.includes(q) ||
          s.name.toLowerCase().includes(q) ||
          s.group.toLowerCase().includes(q)
        );
      })
      .sort((a, b) => exactIdScore(b.stat_id) - exactIdScore(a.stat_id))
      .slice(0, 25);

    const builtinMatches = catalog
      .filter(
        (s) =>
          !customStatIdSet.has(s.id.toUpperCase()) &&
          (!q ||
            s.id.toLowerCase().includes(q) ||
            s.group.toLowerCase().includes(q) ||
            s.description.toLowerCase().includes(q))
      )
      .sort((a, b) => exactIdScore(b.id) - exactIdScore(a.id))
      .slice(0, 45);

    const nativeMatches = popupStats
      .filter((s) => s.stat_id.toLowerCase().startsWith('h2n_'))
      .sort((a, b) => exactIdScore(b.stat_id) - exactIdScore(a.stat_id));
    const nativeIdSet = new Set(nativeMatches.map((s) => s.stat_id.toLowerCase()));
    const globalMatches = globalPopupStats
      .filter(
        (s) =>
          s.stat_id.toLowerCase().startsWith('h2n_') &&
          !nativeIdSet.has(s.stat_id.toLowerCase())
      )
      .sort((a, b) => exactIdScore(b.stat_id) - exactIdScore(a.stat_id));
    return { customMatches, builtinMatches, nativeMatches, globalMatches };
  }, [customStats, customStatIdSet, catalog, statSearch, popupStats, globalPopupStats]);

  // Save handler
  const handleSave = async (saveAndOpen: boolean) => {
    const cleaned = sanitizePopupForSave(draft, tr('Вкладка', 'Tab'));
    if (!cleaned.name) {
      setErrorMsg(tr('Введите название попапа перед сохранением.', 'Enter a popup name before saving.'));
      onNotify('bad', tr('Введите название попапа', 'Enter popup name'));
      return;
    }
    setSaving(true);
    setErrorMsg(null);
    try {
      const payload = {
        popup: cleaned,
        name: cleaned.name,
        ...(h2nSourcePopupIds.length > 0 ? { h2n_source_popup_ids: h2nSourcePopupIds } : {}),
      };
      const res =
        savedPopupId != null
          ? await api.updatePopup(savedPopupId, payload)
          : await api.createPopup(payload);
      setSavedPopupId(res.popup.popup_id);
      const savedSnap = JSON.stringify(cleaned);
      const curHist = historyRef.current;
      const curIdx = Math.min(historyIdxRef.current, Math.max(0, curHist.length - 1));
      const nextHist =
        curHist.length > 0
          ? curHist.map((item, idx) => (idx === curIdx ? cleaned : item))
          : [cleaned];
      historyRef.current = nextHist;
      historyIdxRef.current = curIdx;
      setHistory(nextHist);
      setHistoryIdx(curIdx);
      setBaselineJson(savedSnap);
      if (res.warnings && res.warnings.length > 0) {
        onNotify('info', `${tr('Сохранено с предупреждениями', 'Saved with warnings')}: ${res.warnings[0]}`);
      } else {
        onNotify(
          'good',
          saveAndOpen
            ? tr(`Попап «${res.popup.name}» сохранён и открыт`, `Saved and opened "${res.popup.name}"`)
            : tr(`Попап «${res.popup.name}» сохранён`, `Saved "${res.popup.name}"`)
        );
      }
      onCatalogChanged?.();
      onSaved(res.popup, saveAndOpen);
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : tr('Ошибка сохранения попапа', 'Failed to save popup');
      setErrorMsg(msg);
      onNotify('bad', msg);
    } finally {
      setSaving(false);
    }
  };

  const handleCloseClick = () => {
    if (isDirty && !confirmDiscardOpen) {
      setConfirmDiscardOpen(true);
      return;
    }
    onClose();
  };

  const applyCellStyle = (patch: Partial<PopupCellStyle>) => {
    updateActivePage((page) => applyStyleToRect(page, effectivePanelIdx, selRect, patch));
  };

  // Color ranges helpers
  const curColorRanges: PopupColorRange[] = selectedCell?.style?.color_ranges ?? [];
  const updateColorRanges = (nextRanges: PopupColorRange[]) => {
    applyCellStyle({ color_ranges: nextRanges });
  };

  // Precompute grid slots skipping spanned shadow coordinates
  const gridSlots = useMemo(() => {
    if (!activePage) return [];
    const occupied = new Set<string>();
    const items: Array<{
      row: number;
      col: number;
      rowSpan: number;
      colSpan: number;
      cell: RawPopupCell | null;
    }> = [];
    for (let r = 0; r < dims.rows; r += 1) {
      for (let c = 0; c < dims.cols; c += 1) {
        const key = `${r}:${c}`;
        if (occupied.has(key)) continue;
        const hit = findCoveringCell(activePage, effectivePanelIdx, r, c);
        if (hit && hit.cell.row === r && hit.cell.col === c) {
          const rs = Math.max(1, hit.cell.row_span || 1);
          const cs = Math.max(1, hit.cell.col_span || 1);
          for (let rr = r; rr < r + rs; rr += 1) {
            for (let cc = c; cc < c + cs; cc += 1) {
              occupied.add(`${rr}:${cc}`);
            }
          }
          items.push({ row: r, col: c, rowSpan: rs, colSpan: cs, cell: hit.cell });
        } else {
          items.push({ row: r, col: c, rowSpan: 1, colSpan: 1, cell: null });
        }
      }
    }
    return items;
  }, [activePage, effectivePanelIdx, dims]);

  const currentStatKey =
    selectedCell?.content.kind === 'bound_stat' ? selectedCell.content.stat_key : '';
  const selectedCustomStat = customStats.find(
    (s) => s.stat_id.toUpperCase() === currentStatKey.toUpperCase()
  );

  return (
    <div className="pop-editor-shell" ref={containerRef}>
      {/* Top Header Bar */}
      <div className="pop-editor-header">
        <div className="pop-editor-header-left">
          <span className="pop-editor-badge">
            <LayoutGrid size={13} />
            {mode === 'create' ? tr('Новый попап', 'New Popup') : tr('Редактор попапа', 'Popup Editor')}
          </span>
          <input
            type="text"
            className="pd-input pop-editor-name-input"
            value={draft.name}
            onChange={(e) => commitDraft((prev) => ({ ...prev, name: e.target.value }), 'popup-name')}
            placeholder={tr('Название попапа...', 'Popup name...')}
            aria-label={tr('Название попапа', 'Popup name')}
          />
          <PdSelect
            size="sm"
            value={(draft.tabs_placement ?? 'top_left') as PopupTabsPlacement}
            onChange={(val) => commitDraft((prev) => ({ ...prev, tabs_placement: val }))}
            options={tabsPlacementOptions}
            ariaLabel={tr('Расположение вкладок', 'Tabs placement')}
          />
          {hasEmbeddedH2nDefs && (
            <span
              className="pop-editor-h2n-badge"
              title={tr(
                'Фильтры и формулы H2N3 сохраняются',
                'H2N3 filters & formulas preserved'
              )}
            >
              <ShieldCheck size={13} />
              <span>{tr('H2N3-логика сохраняется', 'H2N3 preserved')}</span>
            </span>
          )}
        </div>

        <div className="pop-editor-header-right">
          <button
            type="button"
            className="pd-btn sm ghost"
            onClick={handleUndo}
            disabled={!canUndo}
            title={tr('Отменить (Ctrl+Z)', 'Undo (Ctrl+Z)')}
          >
            <Undo2 size={14} />
          </button>
          <button
            type="button"
            className="pd-btn sm ghost"
            onClick={handleRedo}
            disabled={!canRedo}
            title={tr('Повторить (Ctrl+Y)', 'Redo (Ctrl+Y)')}
          >
            <Redo2 size={14} />
          </button>
          <button
            type="button"
            className="pd-btn sm"
            onClick={() => void handleSave(false)}
            disabled={saving}
          >
            <Save size={14} />
            <span>{tr('Сохранить', 'Save')}</span>
          </button>
          <button
            type="button"
            className="pd-btn sm gold"
            onClick={() => void handleSave(true)}
            disabled={saving}
          >
            <Check size={14} />
            <span>{tr('Сохранить и открыть', 'Save & Open')}</span>
          </button>
          {confirmDiscardOpen ? (
            <div className="pop-editor-discard-inline">
              <span>{tr('Не сохранено:', 'Unsaved:')}</span>
              <button type="button" className="pd-btn xs danger" onClick={onClose}>
                {tr('Выйти', 'Discard')}
              </button>
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => setConfirmDiscardOpen(false)}
              >
                {tr('Остаться', 'Stay')}
              </button>
            </div>
          ) : (
            <button type="button" className="pd-btn sm ghost" onClick={handleCloseClick}>
              <X size={14} />
              <span>{tr('Закрыть', 'Close')}</span>
            </button>
          )}
        </div>
      </div>

      {/* Quick Starter Template Switcher in Create Mode */}
      {mode === 'create' && savedPopupId == null && (
        <div className="pop-editor-templates">
          <span className="pop-editor-templates-label">{tr('Шаблон старта:', 'Template:')}</span>
          {(
            [
              ['blocks', tr('Базовый обзор', 'Basic Overview')],
              ['table', tr('Таблица по улицам', 'Street Grid')],
              ['matrix', tr('Позиционная матрица', 'Position Matrix')],
              ['blank', tr('Пустой макет 8×6', 'Blank 8×6')],
            ] as Array<[PopupTemplateKind, string]>
          ).map(([kind, label]) => (
            <button
              key={kind}
              type="button"
              className={`pd-chip ${templateKind === kind ? 'active' : ''}`}
              aria-pressed={templateKind === kind}
              onClick={() => {
                setTemplateKind(kind);
                commitDraft((prev) => buildTemplatePopup(kind, prev.name, lang));
                setActivePageIdx(0);
                setActivePanelIdx(0);
                setSelAnchor({ row: 0, col: 0 });
                setSelFocus({ row: 0, col: 0 });
              }}
            >
              {label}
            </button>
          ))}
        </div>
      )}

      {errorMsg && <div className="pop-editor-error">{errorMsg}</div>}

      {/* Tabs / Pages Manager Bar */}
      <div className="pop-editor-tabs-bar">
        <div className="pop-editor-tabs-list">
          {draft.pages.length >= 10 && (
            <input
              type="text"
              className="pd-input xs pop-editor-tab-filter"
              value={tabFilter}
              onChange={(e) => setTabFilter(e.target.value)}
              placeholder={tr('Поиск вкладок...', 'Filter tabs...')}
              aria-label={tr('Фильтр вкладок', 'Filter tabs')}
            />
          )}
          {draft.pages.map((p, idx) => {
            const tabQ = tabFilter.trim().toLowerCase();
            if (
              tabQ &&
              idx !== safePageIdx &&
              !(p.title || '').toLowerCase().includes(tabQ) &&
              !(p.path || '').toLowerCase().includes(tabQ)
            ) {
              return null;
            }
            return (
              <button
                key={`${p.id}_${idx}`}
                type="button"
                draggable
                className={`pop-editor-tab-pill ${idx === safePageIdx ? 'is-active' : ''} ${dragOverTabIdx === idx && dragTabIdx !== idx ? 'is-drop-target' : ''}`}
                title={tr('Клик — открыть · Двойной клик — переименовать · Перетащите для порядка', 'Click to switch · Double-click to rename · Drag to reorder')}
                onClick={() => {
                  setActivePageIdx(idx);
                  setActivePanelIdx(p.panels?.[0]?.panel_idx ?? 0);
                  setSelAnchor({ row: 0, col: 0 });
                  setSelFocus({ row: 0, col: 0 });
                  setConfirmDeleteTabIdx(null);
                }}
                onDoubleClick={() => {
                  setActivePageIdx(idx);
                  window.setTimeout(() => {
                    tabTitleInputRef.current?.focus();
                    tabTitleInputRef.current?.select();
                  }, 20);
                }}
                onDragStart={() => setDragTabIdx(idx)}
                onDragOver={(e) => {
                  e.preventDefault();
                  if (dragTabIdx !== null && dragOverTabIdx !== idx) setDragOverTabIdx(idx);
                }}
                onDragLeave={() => setDragOverTabIdx((cur) => (cur === idx ? null : cur))}
                onDrop={(e) => {
                  e.preventDefault();
                  handleReorderPage(dragTabIdx, idx);
                  setDragTabIdx(null);
                  setDragOverTabIdx(null);
                }}
                onDragEnd={() => {
                  setDragTabIdx(null);
                  setDragOverTabIdx(null);
                }}
              >
                {p.title || `${tr('Вкладка', 'Tab')} ${idx + 1}`}
              </button>
            );
          })}
          <button
            type="button"
            className="pd-btn xs gold"
            onClick={handleAddPage}
            title={tr('Добавить вкладку', 'Add tab')}
          >
            <Plus size={12} />
            <span>{tr('Вкладка', 'Tab')}</span>
          </button>
          <button
            type="button"
            className="pd-btn xs"
            data-testid="popup-editor-import-tabs-btn"
            onClick={openImportTabsModal}
            disabled={popups.length === 0}
            title={tr('Импортировать вкладки из другого попапа (сборная солянка)', 'Import tabs from another popup')}
          >
            <FolderInput size={12} />
            <span>{tr('Из попапа', 'From Popup')}</span>
          </button>
          <button
            type="button"
            className="pd-btn xs ghost"
            onClick={handleDuplicatePage}
            title={tr('Дублировать текущую вкладку', 'Duplicate current tab')}
          >
            <Copy size={12} />
          </button>
          <button
            type="button"
            className="pd-btn xs ghost"
            onClick={() => handleMovePage(-1)}
            disabled={safePageIdx === 0}
            title={tr('Сдвинуть вкладку влево', 'Move tab left')}
          >
            <ArrowLeft size={12} />
          </button>
          <button
            type="button"
            className="pd-btn xs ghost"
            onClick={() => handleMovePage(1)}
            disabled={safePageIdx >= draft.pages.length - 1}
            title={tr('Сдвинуть вкладку вправо', 'Move tab right')}
          >
            <ArrowRight size={12} />
          </button>
          {confirmDeleteTabIdx === safePageIdx ? (
            <div className="pop-editor-inline-confirm">
              <button
                type="button"
                className="pd-btn xs danger"
                onClick={handleDeletePage}
              >
                {tr(`Удалить (${activePage?.cells?.length ?? 0} яч.)`, `Delete (${activePage?.cells?.length ?? 0})`)}
              </button>
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => setConfirmDeleteTabIdx(null)}
              >
                {tr('Отмена', 'Cancel')}
              </button>
            </div>
          ) : (
            <button
              type="button"
              className="pd-btn xs ghost-danger"
              onClick={handleDeletePage}
              disabled={draft.pages.length <= 1}
              title={tr('Удалить текущую вкладку', 'Delete current tab')}
            >
              <Trash2 size={12} />
            </button>
          )}
        </div>

        {activePage && (
          <div className="pop-editor-page-fields">
            <label className="pop-editor-inline-field">
              <span>{tr('Заголовок:', 'Title:')}</span>
              <input
                ref={tabTitleInputRef}
                type="text"
                className="pd-input xs"
                value={activePage.title}
                onChange={(e) => {
                  const val = e.target.value;
                  updateActivePage(
                    (p) => ({
                      ...p,
                      title: val,
                      path: p.path === p.title || !p.path.trim() ? val : p.path,
                    }),
                    `page-title:${safePageIdx}`
                  );
                }}
              />
            </label>
            <label className="pop-editor-inline-field">
              <span>{tr('Путь:', 'Path:')}</span>
              <input
                type="text"
                className="pd-input xs"
                value={activePage.path}
                onChange={(e) => {
                  const val = e.target.value;
                  updateActivePage((p) => ({ ...p, path: val }), `page-path:${safePageIdx}`);
                }}
              />
            </label>
            {activePage.panels && activePage.panels.length > 1 && (
              <div className="pop-editor-inline-field">
                <span>{tr('Панель:', 'Panel:')}</span>
                <PdSelect
                  size="xs"
                  value={String(effectivePanelIdx)}
                  onChange={(v) => {
                    setActivePanelIdx(Number(v));
                    setSelAnchor({ row: 0, col: 0 });
                    setSelFocus({ row: 0, col: 0 });
                  }}
                  options={activePage.panels.map((pm) => ({
                    value: String(pm.panel_idx),
                    label: `#${pm.panel_idx + 1} (${pm.rows}×${pm.cols})`,
                  }))}
                />
              </div>
            )}
          </div>
        )}
      </div>

      {/* Main 2-column Workspace */}
      <div className="pop-editor-body">
        {/* Left: Grid Tools + Interactive WYSIWYG Canvas */}
        <div className="pop-editor-canvas-col">
          <div className="pop-editor-grid-tools">
            <button
              type="button"
              className="pd-btn xs"
              onClick={() =>
                updateActivePage((p) => insertGridRow(p, effectivePanelIdx, activeCellRow + 1))
              }
              title={tr('Вставить строку ниже', 'Insert row below')}
            >
              <Rows2 size={12} />
              <span>+ {tr('Строка', 'Row')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs ghost"
              disabled={dims.rows <= 1}
              onClick={() =>
                updateActivePage((p) => deleteGridRow(p, effectivePanelIdx, activeCellRow))
              }
              title={tr('Удалить текущую строку', 'Delete current row')}
            >
              <Minus size={12} />
              <span>{tr('Строка', 'Row')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              onClick={() =>
                updateActivePage((p) => insertGridCol(p, effectivePanelIdx, activeCellCol + 1))
              }
              title={tr('Вставить столбец справа', 'Insert column right')}
            >
              <Columns2 size={12} />
              <span>+ {tr('Столбец', 'Col')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs ghost"
              disabled={dims.cols <= 1}
              onClick={() =>
                updateActivePage((p) => deleteGridCol(p, effectivePanelIdx, activeCellCol))
              }
              title={tr('Удалить текущий столбец', 'Delete current column')}
            >
              <Minus size={12} />
              <span>{tr('Столбец', 'Col')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              onClick={() => {
                const targetRow = activePage
                  ? sectionInsertRow(activePage, effectivePanelIdx, activeCellRow + 1)
                  : activeCellRow + 1;
                updateActivePage((p) =>
                  insertSectionHeaderRow(p, effectivePanelIdx, targetRow, tr('Новый блок', 'Section'))
                );
                setSelAnchor({ row: targetRow, col: 0 });
                setSelFocus({ row: targetRow, col: 0 });
              }}
              title={tr('Вставить объединённый заголовок секции во всю ширину', 'Insert merged section header row')}
            >
              <Layers size={12} />
              <span>+ {tr('Секция', 'Section')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              onClick={() => {
                const slot = activePage
                  ? findFreeStatPairSlot(activePage, effectivePanelIdx, activeCellRow, activeCellCol)
                  : { row: activeCellRow, col: activeCellCol };
                updateActivePage((p) =>
                  insertStatPairAt(p, effectivePanelIdx, activeCellRow, activeCellCol, 'VPIP', 'VPIP')
                );
                setSelAnchor({ row: slot.row, col: slot.col + 1 });
                setSelFocus({ row: slot.row, col: slot.col + 1 });
              }}
              title={tr('Вставить пару: слева подпись, справа ячейка стата', 'Insert Label + Stat pair')}
            >
              <Plus size={12} />
              <span>{tr('Пара (Текст+Стат)', 'Pair')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              disabled={!canMerge}
              onClick={() =>
                updateActivePage((p) => mergeRectCells(p, effectivePanelIdx, selRect, lang))
              }
              title={tr('Объединить выделенный диапазон (Shift+клик)', 'Merge selected cells (Shift+click)')}
            >
              <Merge size={12} />
              <span>{tr('Объединить', 'Merge')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              disabled={!canSplit}
              onClick={() =>
                updateActivePage((p) =>
                  splitCellAt(p, effectivePanelIdx, activeCellRow, activeCellCol)
                )
              }
              title={tr('Разъединить ячейку', 'Split merged cell')}
            >
              <Split size={12} />
              <span>{tr('Разъединить', 'Split')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              data-testid="popup-editor-copy-btn"
              onClick={handleCopyRange}
              title={tr('Копировать выделенный диапазон (Ctrl+C)', 'Copy selected range (Ctrl+C)')}
            >
              <Copy size={12} />
              <span>{tr('Копировать', 'Copy')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs"
              data-testid="popup-editor-cut-btn"
              onClick={handleCutRange}
              title={tr('Вырезать выделенный диапазон (Ctrl+X)', 'Cut selected range (Ctrl+X)')}
            >
              <Scissors size={12} />
            </button>
            <button
              type="button"
              className="pd-btn xs"
              data-testid="popup-editor-paste-btn"
              disabled={!rangeClipboard}
              onClick={() => handlePasteRange(false)}
              title={tr('Вставить диапазон (Ctrl+V)', 'Paste range (Ctrl+V)')}
            >
              <Clipboard size={12} />
              <span>{tr('Вставить', 'Paste')}</span>
              {rangeClipboard && (
                <span className="pop-editor-clip-badge">
                  {rangeClipboard.height}×{rangeClipboard.width}
                </span>
              )}
            </button>
            <button
              type="button"
              className="pd-btn xs"
              data-testid="popup-editor-paste-style-btn"
              disabled={!rangeClipboard}
              onClick={() => handlePasteRange(true)}
              title={tr('Вставить только стиль (Ctrl+Shift+V)', 'Paste style only (Ctrl+Shift+V)')}
            >
              <Paintbrush size={12} />
              <span>{tr('Стиль', 'Style')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs ghost-danger"
              onClick={handleClearRange}
              title={tr('Очистить диапазон (Delete)', 'Clear range (Delete)')}
            >
              <Eraser size={12} />
              <span>{tr('Очистить', 'Clear')}</span>
            </button>
          </div>

          <div className="pop-editor-canvas-hint">
            <span>
              {tr(
                'Протяжка мышью или Shift+клик — диапазон · Ctrl+C/X/V — буфер · Ctrl+Shift+V — стиль · Del — очистить',
                'Drag or Shift+click — range · Ctrl+C/X/V — copy/cut/paste · Ctrl+Shift+V — style · Del — clear'
              )}
            </span>
            <span className="pop-editor-dims-tag">
              {dims.rows} × {dims.cols}
            </span>
          </div>

          <div className="pop-editor-canvas-wrap">
            <div
              className="pop-editor-grid"
              style={{
                gridTemplateColumns: `repeat(${dims.cols}, minmax(68px, 1fr))`,
                gridTemplateRows: `repeat(${dims.rows}, minmax(34px, auto))`,
              }}
            >
              {gridSlots.map(({ row, col, rowSpan, colSpan, cell }) => {
                const inRange =
                  row <= selRect.r1 &&
                  row + rowSpan - 1 >= selRect.r0 &&
                  col <= selRect.c1 &&
                  col + colSpan - 1 >= selRect.c0;
                const isAnchor = row === activeCellRow && col === activeCellCol;
                const st = cell?.style;
                const kind = cell?.content.kind ?? 'empty';
                const ranges = st?.color_ranges ?? [];

                return (
                  <button
                    key={`${row}:${col}`}
                    type="button"
                    className={`pop-ed-cell kind-${kind} ${inRange ? 'is-in-range' : ''} ${isAnchor ? 'is-selected' : ''}`}
                    style={{
                      gridRow: `${row + 1} / span ${rowSpan}`,
                      gridColumn: `${col + 1} / span ${colSpan}`,
                      background: st?.bg ?? undefined,
                      color: st?.fg ?? undefined,
                      fontWeight: st?.bold ? 700 : undefined,
                      textDecoration: st?.underline ? 'underline' : undefined,
                      justifyContent:
                        st?.align === 'left'
                          ? 'flex-start'
                          : st?.align === 'right'
                            ? 'flex-end'
                            : 'center',
                      fontSize: st?.font_size ? `${st.font_size}px` : undefined,
                    }}
                    onMouseDown={(e) => {
                      if (e.button !== 0) return;
                      if (e.shiftKey) {
                        setSelFocus({ row: row + rowSpan - 1, col: col + colSpan - 1 });
                      } else {
                        draggingGridRef.current = true;
                        setSelAnchor({ row, col });
                        setSelFocus({ row: row + rowSpan - 1, col: col + colSpan - 1 });
                      }
                    }}
                    onMouseEnter={() => {
                      if (!draggingGridRef.current) return;
                      setSelFocus({ row: row + rowSpan - 1, col: col + colSpan - 1 });
                    }}
                    onClick={(e) => {
                      if (e.detail === 0) {
                        if (e.shiftKey) {
                          setSelFocus({ row: row + rowSpan - 1, col: col + colSpan - 1 });
                        } else {
                          setSelAnchor({ row, col });
                          setSelFocus({ row, col });
                        }
                      }
                    }}
                  >
                    {kind === 'empty' ? (
                      <span className="pop-ed-empty-dot">+</span>
                    ) : kind === 'text' && cell?.content.kind === 'text' ? (
                      <span className="pop-ed-text">{cell.content.text || tr('(текст)', '(text)')}</span>
                    ) : kind === 'bound_stat' && cell?.content.kind === 'bound_stat' ? (
                      <div className="pop-ed-stat">
                        <span className="pop-ed-stat-title">
                          {cell.label?.trim() || cell.content.stat_key}
                        </span>
                        <span className="pop-ed-stat-meta">
                          <span>{cell.content.stat_key}</span>
                          {cell.content.display_metric && (
                            <span className="pop-ed-metric-tag">
                              {defaultMetricLabel(cell.content.display_metric, tr('EV/случ', 'EV/case'))}
                            </span>
                          )}
                          {ranges.length > 0 && (
                            <span className="pop-ed-range-dots">
                              {ranges.slice(0, 4).map((rg, ri) => (
                                <i key={ri} style={{ background: rg.fg ?? '#3ddc84' }} />
                              ))}
                            </span>
                          )}
                        </span>
                      </div>
                    ) : (
                      <span className="pop-ed-native">
                        {cell ? describeRawCellContent(cell.content, lang) : 'H2N'}
                      </span>
                    )}
                  </button>
                );
              })}
            </div>
          </div>
        </div>

        {/* Right: Selected Cell Properties Inspector */}
        <aside className="pop-editor-props">
          <div className="pop-editor-props-head">
            <span>
              {tr('Ячейка', 'Cell')} R{activeCellRow + 1}:C{activeCellCol + 1}
              {canSplit && selectedCell ? ` (${selectedCell.row_span}×${selectedCell.col_span})` : ''}
            </span>
          </div>

          {/* Kind Switch */}
          <div className="pop-editor-kind-switch">
            <button
              type="button"
              className={`pd-chip ${!selectedCell || selectedCell.content.kind === 'empty' ? 'active' : ''}`}
              onClick={() => handleCellKindSwitch('empty')}
            >
              {tr('Пусто', 'Empty')}
            </button>
            <button
              type="button"
              className={`pd-chip ${selectedCell?.content.kind === 'text' ? 'active' : ''}`}
              onClick={() => handleCellKindSwitch('text')}
            >
              <Type size={12} />
              <span>{tr('Текст', 'Text')}</span>
            </button>
            <button
              type="button"
              className={`pd-chip ${selectedCell?.content.kind === 'bound_stat' ? 'active' : ''}`}
              onClick={() => handleCellKindSwitch('bound_stat')}
            >
              <Sparkles size={12} />
              <span>{tr('Стат', 'Stat')}</span>
            </button>
          </div>

          {/* Native H2N3 cell preservation notice + metadata editing */}
          {selectedCell &&
            selectedCell.content.kind !== 'empty' &&
            selectedCell.content.kind !== 'text' &&
            selectedCell.content.kind !== 'bound_stat' && (() => {
              const c = selectedCell.content;
              const nativeStatId =
                c.kind === 'filter_stat'
                  ? `h2n_f_${c.filter_id}`
                  : c.kind === 'expression_stat'
                    ? `h2n_e_${c.expression_id}`
                    : c.kind === 'hands_counter'
                      ? (c.filter_id === 0 ? 'HANDS' : `h2n_f_${c.filter_id}`)
                      : c.kind === 'postflop_diagram' || c.kind === 'preflop_diagram'
                        ? (c.filter_id === 0 ? null : `h2n_f_${c.filter_id}`)
                        : null;
              return (
                <div className="pop-editor-prop-section pop-editor-native-card">
                  <div className="pop-editor-native-title">
                    {tr('Встроенная ячейка H2N3:', 'Preserved H2N3 cell:')}
                  </div>
                  <div className="pop-editor-native-desc">
                    {describeRawCellContent(c, lang)}
                  </div>
                  {nativeStatId && (
                    <div className="pop-editor-native-id-row">
                      <code>{nativeStatId}</code>
                      <button
                        type="button"
                        className="pd-btn xs ghost"
                        title={tr('Скопировать ID стата', 'Copy stat ID')}
                        onClick={() => {
                          if (!navigator.clipboard?.writeText) {
                            onNotify('bad', tr('Буфер обмена недоступен', 'Clipboard unavailable'));
                            return;
                          }
                          navigator.clipboard
                            .writeText(nativeStatId)
                            .then(() => {
                              onNotify('info', `${tr('Скопирован ID', 'Copied ID')}: ${nativeStatId}`);
                            })
                            .catch(() => {
                              onNotify('bad', tr('Не удалось скопировать ID', 'Failed to copy ID'));
                            });
                        }}
                      >
                        <Copy size={11} />
                        <span>ID</span>
                      </button>
                    </div>
                  )}
                  <label className="pop-editor-field">
                    <span>{tr('Подпись ячейки', 'Cell label')}</span>
                    <input
                      type="text"
                      className="pd-input xs"
                      value={selectedCell.label ?? ''}
                      onChange={(e) => {
                        const lbl = e.target.value;
                        updateSelectedCell((prev) => (prev ? { ...prev, label: lbl } : prev));
                      }}
                    />
                  </label>
                  <div className="pop-editor-two-cols">
                    <label className="pop-editor-field">
                      <span>{tr('Знаков', 'Decimals')}</span>
                      <PdSelect
                        size="xs"
                        fullWidth
                        value={
                          selectedCell.style?.decimals == null ? '' : String(selectedCell.style.decimals)
                        }
                        onChange={(d) =>
                          applyCellStyle({ decimals: d === '' ? null : Number(d) })
                        }
                        options={decimalsOptions}
                      />
                    </label>
                    <label className="pop-editor-field">
                      <span>{tr('Мин. выборка (n)', 'Min sample')}</span>
                      <input
                        type="number"
                        min={0}
                        className="pd-input xs"
                        value={selectedCell.style?.min_sample ?? ''}
                        placeholder="0"
                        onChange={(e) => {
                          const raw = e.target.value.trim();
                          applyCellStyle({
                            min_sample: raw === '' ? null : Math.max(0, Number(raw) || 0),
                          });
                        }}
                      />
                    </label>
                  </div>
                  <p className="pop-editor-native-note">
                    {tr(
                      'Логика H2N3 сохранится. Можно заменить на Текст или Стат выше.',
                      'H2N3 logic is preserved. Replace with Text or Stat above if needed.'
                    )}
                  </p>
                </div>
              );
            })()}

          {/* TEXT properties */}
          {selectedCell?.content.kind === 'text' && (
            <div className="pop-editor-prop-section">
              <label className="pop-editor-field">
                <span>{tr('Текст ячейки', 'Cell text')}</span>
                <input
                  type="text"
                  className="pd-input sm"
                  value={selectedCell.content.text}
                  onChange={(e) => {
                    const text = e.target.value;
                    updateSelectedCell(
                      (prev) =>
                        prev && prev.content.kind === 'text'
                          ? { ...prev, content: { ...prev.content, text } }
                          : prev,
                      `cell-text:${effectivePanelIdx}:${activeCellRow}:${activeCellCol}`
                    );
                  }}
                />
              </label>
              <label className="pop-editor-field">
                <span>{tr('Тип текста', 'Text kind')}</span>
                <PdSelect
                  size="sm"
                  fullWidth
                  value={selectedCell.content.text_kind ?? 'plain'}
                  onChange={(tk) =>
                    updateSelectedCell((prev) =>
                      prev && prev.content.kind === 'text'
                        ? { ...prev, content: { ...prev.content, text_kind: tk } }
                        : prev
                    )
                  }
                  options={textKindOptions}
                />
              </label>
            </div>
          )}

          {/* BOUND STAT properties */}
          {selectedCell?.content.kind === 'bound_stat' && (
            <div className="pop-editor-prop-section">
              <div className="pop-editor-bound-summary">
                <div>
                  <small>{tr('Привязан стат:', 'Bound stat:')}</small>
                  <b>{selectedCell.content.stat_key}</b>
                </div>
                <div className="pop-editor-bound-actions">
                  <button
                    type="button"
                    className="pd-btn xs gold"
                    onClick={() => setStatModal({ open: true, editStatId: null })}
                  >
                    <Plus size={12} />
                    <span>{tr('Новый стат в ячейку', 'New Stat')}</span>
                  </button>
                  {selectedCustomStat && (
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() =>
                        setStatModal({ open: true, editStatId: selectedCustomStat.stat_id })
                      }
                    >
                      <Pencil size={12} />
                      <span>{tr('Изменить стат', 'Edit Stat')}</span>
                    </button>
                  )}
                </div>
              </div>

              {activeCellCol > 0 && (
                <button
                  type="button"
                  className="pd-btn xs ghost"
                  onClick={handleAutoLabelLeft}
                >
                  <ArrowLeft size={12} />
                  <span>{tr('Автоподпись слева', 'Auto-label Left')}</span>
                </button>
              )}

              {/* Grouped Stat Picker */}
              <div className="pop-editor-stat-picker">
                <div className="pop-editor-search-wrap">
                  <Search size={13} />
                  <input
                    type="text"
                    className="pd-input xs"
                    value={statSearch}
                    onChange={(e) => setStatSearch(e.target.value)}
                    placeholder={tr('Найти стат (VPIP, RFI, свой...)', 'Find stat (VPIP, RFI, custom...)')}
                  />
                </div>
                <div className="pop-editor-stat-results">
                  {filteredStatGroups.customMatches.length > 0 && (
                    <>
                      <div className="pop-editor-group-lbl">{tr('Мои статы', 'Custom Stats')}</div>
                      {filteredStatGroups.customMatches.map((cs) => (
                        <button
                          key={`cs_${cs.stat_id}`}
                          type="button"
                          className={`pop-editor-stat-opt ${currentStatKey.toUpperCase() === cs.stat_id.toUpperCase() ? 'is-cur' : ''}`}
                          onClick={() =>
                            bindStatToSelectedCell(
                              cs.stat_id,
                              cs.name,
                              cs.kind === 'expression' ? 'raw_number' : null,
                              false
                            )
                          }
                        >
                          <b>{cs.name}</b>
                          <small>{cs.stat_id}</small>
                        </button>
                      ))}
                    </>
                  )}
                  {savedPopupId != null && filteredStatGroups.nativeMatches.length > 0 && (
                    <>
                      <div className="pop-editor-group-lbl">
                        {tr('Статы этого попапа', 'This Popup (H2N3)')}
                        {loadingPopupStats ? '…' : ''}
                      </div>
                      {filteredStatGroups.nativeMatches.map((ps) => (
                        <button
                          key={`ps_${ps.stat_id}`}
                          type="button"
                          className={`pop-editor-stat-opt ${currentStatKey.toUpperCase() === ps.stat_id.toUpperCase() ? 'is-cur' : ''}`}
                          title={ps.formula ? `${ps.stat_id} = ${ps.formula}` : ps.stat_id}
                          onClick={() =>
                            bindStatToSelectedCell(
                              ps.stat_id,
                              ps.label,
                              ps.kind === 'expression' ? 'raw_number' : null,
                              false,
                              savedPopupId
                            )
                          }
                        >
                          <div className="pop-editor-stat-main">
                            <b>
                              <span className="pop-editor-stat-title">{ps.label}</span>
                              {ps.page_id === '__h2n_defs__' && (
                                <span className="pop-editor-stat-tag">{tr('формула/фильтр', 'def')}</span>
                              )}
                            </b>
                            {ps.formula && (
                              <span className="pop-editor-stat-formula">{ps.formula}</span>
                            )}
                          </div>
                          <small>{ps.stat_id}</small>
                        </button>
                      ))}
                    </>
                  )}
                  {filteredStatGroups.globalMatches.length > 0 && (
                    <>
                      <div className="pop-editor-group-lbl">
                        {tr('Из других попапов H2N3', 'From Other H2N3 Popups')}
                        {loadingPopupStats ? '…' : ''}
                      </div>
                      {filteredStatGroups.globalMatches.map((gs) => (
                        <button
                          key={`gs_${gs.source_popup_id ?? 0}_${gs.stat_id}`}
                          type="button"
                          className={`pop-editor-stat-opt ${currentStatKey.toUpperCase() === gs.stat_id.toUpperCase() ? 'is-cur' : ''}`}
                          title={gs.formula ? `${gs.stat_id} = ${gs.formula}` : gs.stat_id}
                          onClick={() =>
                            bindStatToSelectedCell(
                              gs.stat_id,
                              gs.label,
                              gs.kind === 'expression' ? 'raw_number' : null,
                              false,
                              gs.source_popup_id ?? null
                            )
                          }
                        >
                          <div className="pop-editor-stat-main">
                            <b>
                              <span className="pop-editor-stat-title">{gs.label}</span>
                              {gs.source_popup_name && (
                                <span className="pop-editor-stat-tag">{gs.source_popup_name}</span>
                              )}
                            </b>
                            {gs.formula && (
                              <span className="pop-editor-stat-formula">{gs.formula}</span>
                            )}
                          </div>
                          <small>{gs.stat_id}</small>
                        </button>
                      ))}
                    </>
                  )}
                  <div className="pop-editor-group-lbl">{tr('Встроенные статы', 'Built-in Stats')}</div>
                  {filteredStatGroups.builtinMatches.map((st) => (
                    <button
                      key={`bi_${st.id}`}
                      type="button"
                      className={`pop-editor-stat-opt ${currentStatKey.toUpperCase() === st.id.toUpperCase() ? 'is-cur' : ''}`}
                      onClick={() =>
                        bindStatToSelectedCell(
                          st.id,
                          st.id,
                          st.value_mode === 'Mean' ? 'raw_number' : st.value_mode === 'Count' ? 'count' : null,
                          false
                        )
                      }
                    >
                      <b>{st.id}</b>
                      <small>{st.group}</small>
                    </button>
                  ))}
                </div>
              </div>

              <label className="pop-editor-field">
                <span>{tr('Подпись', 'Label')}</span>
                <input
                  type="text"
                  className="pd-input xs"
                  value={selectedCell.label ?? ''}
                  onChange={(e) => {
                    const lbl = e.target.value;
                    updateSelectedCell((prev) => (prev ? { ...prev, label: lbl } : prev));
                  }}
                />
              </label>

              <div className="pop-editor-two-cols">
                <label className="pop-editor-field">
                  <span>{tr('Метрика', 'Metric')}</span>
                  <PdSelect
                    size="xs"
                    fullWidth
                    value={selectedCell.content.display_metric ?? ''}
                    onChange={(m) =>
                      updateSelectedCell((prev) =>
                        prev && prev.content.kind === 'bound_stat'
                          ? {
                              ...prev,
                              content: { ...prev.content, display_metric: m || null },
                            }
                          : prev
                      )
                    }
                    options={metricOptions}
                  />
                </label>
                <label className="pop-editor-field">
                  <span>{tr('Знаков', 'Decimals')}</span>
                  <PdSelect
                    size="xs"
                    fullWidth
                    value={
                      selectedCell.style?.decimals == null ? '' : String(selectedCell.style.decimals)
                    }
                    onChange={(d) =>
                      applyCellStyle({ decimals: d === '' ? null : Number(d) })
                    }
                    options={decimalsOptions}
                  />
                </label>
              </div>

              <div className="pop-editor-two-cols">
                <label className="pop-editor-field">
                  <span>{tr('Мин. выборка (n)', 'Min sample')}</span>
                  <input
                    type="number"
                    min={0}
                    className="pd-input xs"
                    value={selectedCell.style?.min_sample ?? ''}
                    placeholder="0"
                    onChange={(e) => {
                      const raw = e.target.value.trim();
                      applyCellStyle({ min_sample: raw === '' ? null : Math.max(0, Number(raw) || 0) });
                    }}
                  />
                </label>
                <label className="pop-editor-check-field">
                  <input
                    type="checkbox"
                    checked={Boolean(selectedCell.content.omit_unit)}
                    onChange={(e) => {
                      const omit = e.target.checked;
                      updateSelectedCell((prev) =>
                        prev && prev.content.kind === 'bound_stat'
                          ? { ...prev, content: { ...prev.content, omit_unit: omit } }
                          : prev
                      );
                    }}
                  />
                  <span>{tr('Без символа %', 'Omit % unit')}</span>
                </label>
              </div>
            </div>
          )}

          {/* Quick Add Stat Button even when empty */}
          {(!selectedCell || selectedCell.content.kind === 'empty') && (
            <div className="pop-editor-prop-section">
              <button
                type="button"
                className="pd-btn sm gold"
                style={{ width: '100%' }}
                onClick={() => setStatModal({ open: true, editStatId: null })}
              >
                <Plus size={14} />
                <span>{tr('+ Новый стат в эту ячейку', '+ New Stat into Cell')}</span>
              </button>
            </div>
          )}

          {/* Style Controls (available when cell is not empty or already styled) */}
          {selectedCell && (
            <div className="pop-editor-prop-section">
              <div className="pop-editor-sec-head">
                <Palette size={13} />
                <span>{tr('Оформление', 'Cell Style')}</span>
              </div>
              <div className="pop-editor-style-presets">
                <button
                  type="button"
                  className="pd-chip"
                  onClick={() => applyCellStyle(EDITOR_STYLE_PRESETS.header())}
                >
                  {tr('Заголовок', 'Header')}
                </button>
                <button
                  type="button"
                  className="pd-chip"
                  onClick={() => applyCellStyle(EDITOR_STYLE_PRESETS.label())}
                >
                  {tr('Подпись', 'Label')}
                </button>
                <button
                  type="button"
                  className="pd-chip"
                  onClick={() => applyCellStyle(EDITOR_STYLE_PRESETS.stat())}
                >
                  {tr('Значение', 'Value')}
                </button>
              </div>

              <div className="pop-editor-format-bar">
                <button
                  type="button"
                  className={`pd-btn xs ${selectedCell.style?.bold ? 'active' : 'ghost'}`}
                  aria-pressed={Boolean(selectedCell.style?.bold)}
                  onClick={() => applyCellStyle({ bold: !selectedCell.style?.bold })}
                >
                  <b>B</b>
                </button>
                <button
                  type="button"
                  className={`pd-btn xs ${selectedCell.style?.underline ? 'active' : 'ghost'}`}
                  aria-pressed={Boolean(selectedCell.style?.underline)}
                  onClick={() => applyCellStyle({ underline: !selectedCell.style?.underline })}
                >
                  <u>U</u>
                </button>
                {(['left', 'center', 'right'] as const).map((al) => (
                  <button
                    key={al}
                    type="button"
                    className={`pd-btn xs ${(selectedCell.style?.align ?? 'center') === al ? 'active' : 'ghost'}`}
                    onClick={() => applyCellStyle({ align: al })}
                  >
                    {al === 'left' ? 'L' : al === 'center' ? 'C' : 'R'}
                  </button>
                ))}
                <input
                  type="number"
                  min={9}
                  max={22}
                  className="pd-input xs pop-editor-fs-input"
                  value={selectedCell.style?.font_size ?? ''}
                  placeholder="px"
                  title={tr('Размер шрифта', 'Font size')}
                  onChange={(e) => {
                    const v = e.target.value.trim();
                    applyCellStyle({
                      font_size: v === '' ? null : Math.max(9, Math.min(22, Number(v) || 12)),
                    });
                  }}
                />
              </div>

              {/* Bg & Fg Swatches */}
              <div className="pop-editor-swatches-row">
                <span>{tr('Фон:', 'Bg:')}</span>
                <div className="pop-editor-swatches">
                  {EDITOR_COLOR_SWATCHES_BG.map((hex) => (
                    <button
                      key={`bg_${hex}`}
                      type="button"
                      className={`pop-ed-swatch ${selectedCell.style?.bg === hex ? 'is-active' : ''}`}
                      style={{ background: hex }}
                      onClick={() => applyCellStyle({ bg: hex })}
                      aria-label={`Bg ${hex}`}
                    />
                  ))}
                  <input
                    type="color"
                    className="pop-ed-color-input"
                    value={normalizeHexColor(selectedCell.style?.bg, '#1d2126')}
                    onChange={(e) => applyCellStyle({ bg: e.target.value })}
                  />
                </div>
              </div>
              <div className="pop-editor-swatches-row">
                <span>{tr('Текст:', 'Text:')}</span>
                <div className="pop-editor-swatches">
                  {EDITOR_COLOR_SWATCHES_FG.map((hex) => (
                    <button
                      key={`fg_${hex}`}
                      type="button"
                      className={`pop-ed-swatch ${selectedCell.style?.fg === hex ? 'is-active' : ''}`}
                      style={{ background: hex }}
                      onClick={() => applyCellStyle({ fg: hex })}
                      aria-label={`Text ${hex}`}
                    />
                  ))}
                  <input
                    type="color"
                    className="pop-ed-color-input"
                    value={normalizeHexColor(selectedCell.style?.fg, '#efebe4')}
                    onChange={(e) => applyCellStyle({ fg: e.target.value })}
                  />
                </div>
              </div>
            </div>
          )}

          {/* Color Ranges Editor */}
          {selectedCell &&
            (selectedCell.content.kind === 'bound_stat' ||
              selectedCell.content.kind === 'filter_stat' ||
              selectedCell.content.kind === 'expression_stat' ||
              selectedCell.content.kind === 'hands_counter') && (
            <div className="pop-editor-prop-section">
              <div className="pop-editor-sec-head">
                <span>{tr('Цветовые пороги значения', 'Color Ranges')}</span>
              </div>
              <div className="pop-editor-style-presets">
                <button
                  type="button"
                  className="pd-chip"
                  onClick={() => updateColorRanges(presetTrafficColorRanges())}
                >
                  {tr('Пороги %', '% Tiers')}
                </button>
                <button
                  type="button"
                  className="pd-chip"
                  onClick={() => updateColorRanges(presetWinrateColorRanges())}
                >
                  {tr('+/− от 0', '+/− at 0')}
                </button>
                {curColorRanges.length > 0 && (
                  <button
                    type="button"
                    className="pd-chip"
                    onClick={() => updateColorRanges([])}
                  >
                    {tr('Очистить', 'Clear')}
                  </button>
                )}
              </div>

              <div className="pop-editor-ranges-list">
                {curColorRanges.map((rg, ri) => (
                  <div key={ri} className="pop-editor-range-row">
                    <input
                      type="number"
                      step="any"
                      className="pd-input xs"
                      placeholder="−∞"
                      value={rg.from ?? ''}
                      onChange={(e) => {
                        const raw = e.target.value.trim();
                        const next = curColorRanges.map((item, j) =>
                          j === ri ? { ...item, from: raw === '' ? null : Number(raw) } : item
                        );
                        updateColorRanges(next);
                      }}
                    />
                    <span className="pop-editor-range-sep">..</span>
                    <input
                      type="number"
                      step="any"
                      className="pd-input xs"
                      placeholder="+∞"
                      value={rg.to ?? ''}
                      onChange={(e) => {
                        const raw = e.target.value.trim();
                        const next = curColorRanges.map((item, j) =>
                          j === ri ? { ...item, to: raw === '' ? null : Number(raw) } : item
                        );
                        updateColorRanges(next);
                      }}
                    />
                    <input
                      type="color"
                      className="pop-ed-color-input"
                      value={normalizeHexColor(rg.fg, '#3ddc84')}
                      onChange={(e) => {
                        const next = curColorRanges.map((item, j) =>
                          j === ri ? { ...item, fg: e.target.value } : item
                        );
                        updateColorRanges(next);
                      }}
                    />
                    <button
                      type="button"
                      className="pd-btn xs ghost-danger"
                      onClick={() =>
                        updateColorRanges(curColorRanges.filter((_, j) => j !== ri))
                      }
                      aria-label={tr('Удалить диапазон', 'Delete range')}
                    >
                      <X size={11} />
                    </button>
                  </div>
                ))}
                <button
                  type="button"
                  className="pd-btn xs"
                  onClick={() =>
                    updateColorRanges([...curColorRanges, { from: 0, to: 100, fg: '#3ddc84' }])
                  }
                >
                  <Plus size={12} />
                  <span>{tr('Добавить диапазон', 'Add Range')}</span>
                </button>
              </div>
            </div>
          )}
        </aside>
      </div>

      {/* Embedded Stat Builder Modal */}
      <Modal
        open={statModal.open}
        onClose={() => setStatModal({ open: false, editStatId: null })}
        closeOnBackdrop={false}
        title={
          statModal.editStatId
            ? tr(`Редактирование стата: ${statModal.editStatId}`, `Edit Stat: ${statModal.editStatId}`)
            : tr('Создать стат и вставить в ячейку', 'Create Stat & Insert into Cell')
        }
        size="xl"
        noBodyPadding
      >
        <div className="pop-editor-statbuilder-wrap">
          <StatBuilderView
            subject={subject}
            filter={filter}
            catalog={catalog}
            numericFields={numericFields}
            popups={popups}
            activePopupId={savedPopupId}
            initialEditStatId={statModal.editStatId}
            onPickSavedStat={(saved) => {
              void loadCustomStats();
              onCatalogChanged?.();
              bindStatToSelectedCell(
                saved.stat_id,
                saved.name,
                saved.kind === 'expression' ? 'raw_number' : null,
                true
              );
              setStatModal({ open: false, editStatId: null });
            }}
            onStatSaved={() => {
              void loadCustomStats();
            }}
            onCatalogChanged={onCatalogChanged}
            onOpenHand={onOpenHand}
            onNotify={onNotify}
          />
        </div>
      </Modal>

      {/* Import Tabs from Another Popup Modal */}
      <Modal
        open={importModalOpen}
        onClose={() => setImportModalOpen(false)}
        title={tr('Импортировать вкладки из попапа', 'Import Tabs from Popup')}
        size="wide"
      >
        <div className="pop-import-tabs-modal">
          <div className="pop-import-tabs-controls">
            <label className="pop-editor-field">
              <span>{tr('Источник попапа', 'Source popup')}</span>
              <PdSelect
                size="sm"
                fullWidth
                value={importSourceId != null ? String(importSourceId) : ''}
                onChange={(v) => setImportSourceId(v ? Number(v) : null)}
                options={popups.map((p) => ({
                  value: String(p.popup_id),
                  label: `${p.name} (${p.page_count} ${tr('вкл.', 'tabs')})`,
                }))}
              />
            </label>
            <label className="pop-editor-field">
              <span>{tr('Поиск вкладки', 'Search tab')}</span>
              <input
                type="text"
                className="pd-input sm"
                value={importTabSearch}
                onChange={(e) => setImportTabSearch(e.target.value)}
                placeholder={tr('Например: Cbet, 3Bet, vs Open...', 'e.g. Cbet, 3Bet, vs Open...')}
              />
            </label>
          </div>

          {(() => {
            const indexedPages = (importSourceRaw?.popup.pages ?? []).map((pg, origIdx) => ({
              pg,
              origIdx,
            }));
            const q = importTabSearch.trim().toLowerCase();
            const visiblePages = q
              ? indexedPages.filter(
                  ({ pg }) =>
                    pg.title.toLowerCase().includes(q) || pg.path.toLowerCase().includes(q)
                )
              : indexedPages;
            return (
              <>
                <div className="pop-import-tabs-actions">
                  <button
                    type="button"
                    className="pd-btn xs ghost"
                    disabled={importLoading || visiblePages.length === 0}
                    onClick={() => {
                      const next = new Set(importCheckedIndices);
                      for (const { origIdx } of visiblePages) next.add(origIdx);
                      setImportCheckedIndices(next);
                    }}
                  >
                    {tr('Выбрать все', 'Select all')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost"
                    disabled={importCheckedIndices.size === 0}
                    onClick={() => setImportCheckedIndices(new Set())}
                  >
                    {tr('Сбросить', 'Clear')}
                  </button>
                  <span className="pop-import-tabs-count">
                    {tr('Выбрано:', 'Selected:')} {importCheckedIndices.size}
                  </span>
                </div>

                <div className="pop-import-tabs-list">
                  {importLoading ? (
                    <div className="pop-import-tabs-empty">
                      {tr('Загрузка вкладок...', 'Loading tabs...')}
                    </div>
                  ) : visiblePages.length === 0 ? (
                    <div className="pop-import-tabs-empty">
                      {tr('Вкладки не найдены', 'No matching tabs')}
                    </div>
                  ) : (
                    visiblePages.map(({ pg, origIdx }) => {
                      const checked = importCheckedIndices.has(origIdx);
                      return (
                        <label
                          key={`${pg.id || 'page'}::${origIdx}`}
                          className={`pop-import-tab-row ${checked ? 'is-checked' : ''}`}
                        >
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={(e) => {
                              const next = new Set(importCheckedIndices);
                              if (e.target.checked) next.add(origIdx);
                              else next.delete(origIdx);
                              setImportCheckedIndices(next);
                            }}
                          />
                          <div className="pop-import-tab-info">
                            <b>{pg.title || `${tr('Вкладка', 'Tab')} ${origIdx + 1}`}</b>
                            {pg.path && pg.path !== pg.title && <small>{pg.path}</small>}
                          </div>
                          <span className="pop-import-tab-meta">
                            {pg.rows}×{pg.cols} · {pg.cells.length} {tr('яч.', 'cells')}
                          </span>
                        </label>
                      );
                    })
                  )}
                </div>
              </>
            );
          })()}

          <div className="pop-import-tabs-footer">
            <button
              type="button"
              className="pd-btn ghost"
              onClick={() => setImportModalOpen(false)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn gold"
              data-testid="popup-import-tabs-confirm"
              disabled={importCheckedIndices.size === 0}
              onClick={handleConfirmImportTabs}
            >
              <FolderInput size={14} />
              <span>
                {tr(
                  `Импортировать вкладки (${importCheckedIndices.size})`,
                  `Import Tabs (${importCheckedIndices.size})`
                )}
              </span>
            </button>
          </div>
        </div>
      </Modal>
    </div>
  );
};
