import type {
  PopupCellStyle,
  PopupColorRange,
  RawCellKind,
  RawPopupCell,
  RawPopupLayout,
  RawPopupPage,
} from '../../api/types';

export type PopupTemplateKind = 'blocks' | 'table' | 'matrix' | 'blank';

export interface CellCoord {
  row: number;
  col: number;
}

export interface GridRect {
  r0: number;
  c0: number;
  r1: number;
  c1: number;
}

export const EDITOR_STYLE_PRESETS = {
  header: (): PopupCellStyle => ({
    bg: '#1c2026',
    fg: '#e8b873',
    bold: true,
    align: 'center',
    valign: 'center',
    border_color: '#343b44',
    border_sides: 'all',
    border_width: 1,
  }),
  label: (): PopupCellStyle => ({
    bg: '#16191d',
    fg: '#d4cfc6',
    bold: false,
    align: 'left',
    valign: 'center',
    border_color: '#2a2e31',
    border_sides: 'all',
    border_width: 1,
  }),
  stat: (): PopupCellStyle => ({
    bg: '#1d2126',
    fg: '#efebe4',
    bold: true,
    align: 'center',
    valign: 'center',
    border_color: '#2a2e31',
    border_sides: 'all',
    border_width: 1,
  }),
};

export const EDITOR_COLOR_SWATCHES_BG = [
  '#16191d',
  '#1c2026',
  '#1d2126',
  '#232931',
  '#2a2216',
  '#162920',
  '#2d1c1e',
  '#1a2533',
];

export const EDITOR_COLOR_SWATCHES_FG = [
  '#efebe4',
  '#e8b873',
  '#3ddc84',
  '#7fb0e0',
  '#e6a23c',
  '#f2777a',
  '#aaa8a3',
  '#ffffff',
];

export function presetTrafficColorRanges(): PopupColorRange[] {
  return [
    { from: null, to: 18, fg: '#7fb0e0' },
    { from: 18, to: 32, fg: '#efebe4' },
    { from: 32, to: null, fg: '#f2777a' },
  ];
}

export function presetWinrateColorRanges(): PopupColorRange[] {
  return [
    { from: null, to: -0.01, fg: '#f2777a' },
    { from: 0, to: null, fg: '#3ddc84' },
  ];
}

export function clonePopup(layout: RawPopupLayout): RawPopupLayout {
  return JSON.parse(JSON.stringify(layout)) as RawPopupLayout;
}

export function normalizeRect(a: CellCoord, b: CellCoord): GridRect {
  return {
    r0: Math.min(a.row, b.row),
    c0: Math.min(a.col, b.col),
    r1: Math.max(a.row, b.row),
    c1: Math.max(a.col, b.col),
  };
}

export function cellPanelIdx(cell: RawPopupCell): number {
  return cell.panel_idx ?? 0;
}

export function getPanelDimensions(
  page: RawPopupPage,
  panelIdx: number
): { rows: number; cols: number } {
  const pMeta = page.panels?.find((p) => p.panel_idx === panelIdx);
  let rows = pMeta ? pMeta.rows : page.rows;
  let cols = pMeta ? pMeta.cols : page.cols;
  for (const cell of page.cells) {
    if (cellPanelIdx(cell) !== panelIdx) continue;
    rows = Math.max(rows, cell.row + Math.max(1, cell.row_span || 1));
    cols = Math.max(cols, cell.col + Math.max(1, cell.col_span || 1));
  }
  return { rows: Math.max(1, rows), cols: Math.max(1, cols) };
}

function syncPagePanelBounds(
  page: RawPopupPage,
  panelIdx: number,
  panelRows: number,
  panelCols: number
): RawPopupPage {
  let nextPanels = page.panels;
  if (nextPanels && nextPanels.length > 0) {
    nextPanels = nextPanels.map((p) =>
      p.panel_idx === panelIdx
        ? { ...p, rows: Math.max(1, panelRows), cols: Math.max(1, panelCols) }
        : p
    );
  }
  let maxRows = nextPanels && nextPanels.length > 0 ? 1 : Math.max(1, panelRows);
  let maxCols = nextPanels && nextPanels.length > 0 ? 1 : Math.max(1, panelCols);
  if (nextPanels) {
    for (const p of nextPanels) {
      maxRows = Math.max(maxRows, p.rows);
      maxCols = Math.max(maxCols, p.cols);
    }
  }
  for (const cell of page.cells) {
    maxRows = Math.max(maxRows, cell.row + Math.max(1, cell.row_span || 1));
    maxCols = Math.max(maxCols, cell.col + Math.max(1, cell.col_span || 1));
  }
  return {
    ...page,
    rows: maxRows,
    cols: maxCols,
    panels: nextPanels,
  };
}

export function findCoveringCell(
  page: RawPopupPage,
  panelIdx: number,
  row: number,
  col: number
): { cell: RawPopupCell; idx: number } | null {
  for (let i = 0; i < page.cells.length; i += 1) {
    const cell = page.cells[i];
    if (cellPanelIdx(cell) !== panelIdx) continue;
    const rs = Math.max(1, cell.row_span || 1);
    const cs = Math.max(1, cell.col_span || 1);
    if (row >= cell.row && row < cell.row + rs && col >= cell.col && col < cell.col + cs) {
      return { cell, idx: i };
    }
  }
  return null;
}

function cellRect(cell: RawPopupCell): GridRect {
  return {
    r0: cell.row,
    c0: cell.col,
    r1: cell.row + Math.max(1, cell.row_span || 1) - 1,
    c1: cell.col + Math.max(1, cell.col_span || 1) - 1,
  };
}

function rectsOverlap(a: GridRect, b: GridRect): boolean {
  return !(a.r1 < b.r0 || a.r0 > b.r1 || a.c1 < b.c0 || a.c0 > b.c1);
}

function rectContains(outer: GridRect, inner: GridRect): boolean {
  return (
    inner.r0 >= outer.r0 &&
    inner.r1 <= outer.r1 &&
    inner.c0 >= outer.c0 &&
    inner.c1 <= outer.c1
  );
}

export function makeTextCell(
  row: number,
  col: number,
  text: string,
  options?: {
    panelIdx?: number;
    rowSpan?: number;
    colSpan?: number;
    style?: PopupCellStyle;
  }
): RawPopupCell {
  return {
    panel_idx: options?.panelIdx ?? 0,
    row,
    col,
    row_span: options?.rowSpan ?? 1,
    col_span: options?.colSpan ?? 1,
    label: null,
    content: {
      kind: 'text',
      text,
      text_kind: 'plain',
    },
    style: options?.style ?? EDITOR_STYLE_PRESETS.label(),
  };
}

export function makeBoundStatCell(
  row: number,
  col: number,
  statKey: string,
  options?: {
    panelIdx?: number;
    rowSpan?: number;
    colSpan?: number;
    label?: string | null;
    displayMetric?: string | null;
    style?: PopupCellStyle;
  }
): RawPopupCell {
  return {
    panel_idx: options?.panelIdx ?? 0,
    row,
    col,
    row_span: options?.rowSpan ?? 1,
    col_span: options?.colSpan ?? 1,
    label: options?.label ?? statKey,
    content: {
      kind: 'bound_stat',
      stat_key: statKey,
      display: null,
      display_metric: options?.displayMetric ?? null,
      ev_street: null,
      omit_unit: true,
    },
    style: options?.style ?? EDITOR_STYLE_PRESETS.stat(),
  };
}

export function isCellStyleDefaultEmpty(style: PopupCellStyle | null | undefined): boolean {
  if (!style) return true;
  return (
    !style.bg &&
    !style.fg &&
    !style.font_size &&
    !style.bold &&
    !style.underline &&
    (!style.color_ranges || style.color_ranges.length === 0) &&
    style.decimals == null &&
    style.min_sample == null
  );
}

export function upsertCellAt(
  page: RawPopupPage,
  panelIdx: number,
  row: number,
  col: number,
  updater: (existing: RawPopupCell | null) => RawPopupCell | null
): RawPopupPage {
  const existingHit = findCoveringCell(page, panelIdx, row, col);
  const existing = existingHit ? existingHit.cell : null;
  const targetRow = existing ? existing.row : row;
  const targetCol = existing ? existing.col : col;
  const nextCell = updater(existing);
  const nextCells = page.cells.filter((c, i) => {
    if (existingHit && i === existingHit.idx) return false;
    if (!nextCell || cellPanelIdx(c) !== panelIdx) return true;
    const nextRect = cellRect({
      ...nextCell,
      row: targetRow,
      col: targetCol,
    });
    return !rectsOverlap(cellRect(c), nextRect);
  });
  if (nextCell && !(nextCell.content.kind === 'empty' && isCellStyleDefaultEmpty(nextCell.style))) {
    nextCells.push({
      ...nextCell,
      panel_idx: panelIdx,
      row: targetRow,
      col: targetCol,
      row_span: Math.max(1, nextCell.row_span || 1),
      col_span: Math.max(1, nextCell.col_span || 1),
    });
  }
  const dims = getPanelDimensions({ ...page, cells: nextCells }, panelIdx);
  return syncPagePanelBounds({ ...page, cells: nextCells }, panelIdx, dims.rows, dims.cols);
}

export function canMergeRect(page: RawPopupPage, panelIdx: number, rect: GridRect): boolean {
  const area = (rect.r1 - rect.r0 + 1) * (rect.c1 - rect.c0 + 1);
  if (area <= 1) return false;
  for (const cell of page.cells) {
    if (cellPanelIdx(cell) !== panelIdx) continue;
    const r = cellRect(cell);
    if (rectsOverlap(r, rect) && !rectContains(rect, r)) {
      return false;
    }
  }
  return true;
}

export function mergeRectCells(
  page: RawPopupPage,
  panelIdx: number,
  rect: GridRect,
  lang: 'ru' | 'en' = 'ru'
): RawPopupPage {
  if (!canMergeRect(page, panelIdx, rect)) return page;
  const inside = page.cells
    .filter((c) => cellPanelIdx(c) === panelIdx && rectContains(rect, cellRect(c)))
    .sort((a, b) => a.row - b.row || a.col - b.col);
  const kept = inside.find((c) => c.content.kind !== 'empty') ?? inside[0] ?? null;
  const remaining = page.cells.filter(
    (c) => !(cellPanelIdx(c) === panelIdx && rectsOverlap(cellRect(c), rect))
  );
  const mergedCell: RawPopupCell = kept
    ? {
        ...kept,
        panel_idx: panelIdx,
        row: rect.r0,
        col: rect.c0,
        row_span: rect.r1 - rect.r0 + 1,
        col_span: rect.c1 - rect.c0 + 1,
      }
    : makeTextCell(rect.r0, rect.c0, lang === 'en' ? 'Section' : 'Секция', {
        panelIdx,
        rowSpan: rect.r1 - rect.r0 + 1,
        colSpan: rect.c1 - rect.c0 + 1,
        style: EDITOR_STYLE_PRESETS.header(),
      });
  remaining.push(mergedCell);
  const dims = getPanelDimensions({ ...page, cells: remaining }, panelIdx);
  return syncPagePanelBounds({ ...page, cells: remaining }, panelIdx, dims.rows, dims.cols);
}

export function splitCellAt(
  page: RawPopupPage,
  panelIdx: number,
  row: number,
  col: number
): RawPopupPage {
  const hit = findCoveringCell(page, panelIdx, row, col);
  if (!hit) return page;
  if ((hit.cell.row_span || 1) <= 1 && (hit.cell.col_span || 1) <= 1) return page;
  const nextCells = page.cells.map((c, idx) =>
    idx === hit.idx ? { ...c, row_span: 1, col_span: 1 } : c
  );
  return { ...page, cells: nextCells };
}

export function insertGridRow(page: RawPopupPage, panelIdx: number, atRow: number): RawPopupPage {
  const dims = getPanelDimensions(page, panelIdx);
  const nextCells = page.cells.map((c) => {
    if (cellPanelIdx(c) !== panelIdx) return c;
    const rs = Math.max(1, c.row_span || 1);
    if (c.row >= atRow) return { ...c, row: c.row + 1 };
    if (c.row < atRow && c.row + rs > atRow) return { ...c, row_span: rs + 1 };
    return c;
  });
  return syncPagePanelBounds({ ...page, cells: nextCells }, panelIdx, dims.rows + 1, dims.cols);
}

export function deleteGridRow(page: RawPopupPage, panelIdx: number, atRow: number): RawPopupPage {
  const dims = getPanelDimensions(page, panelIdx);
  if (dims.rows <= 1) return page;
  const nextCells: RawPopupCell[] = [];
  for (const c of page.cells) {
    if (cellPanelIdx(c) !== panelIdx) {
      nextCells.push(c);
      continue;
    }
    const rs = Math.max(1, c.row_span || 1);
    if (c.row === atRow) {
      if (rs > 1) {
        nextCells.push({ ...c, row_span: rs - 1 });
      }
      continue;
    }
    if (c.row > atRow) {
      nextCells.push({ ...c, row: c.row - 1 });
      continue;
    }
    if (c.row < atRow && c.row + rs > atRow) {
      nextCells.push({ ...c, row_span: Math.max(1, rs - 1) });
      continue;
    }
    nextCells.push(c);
  }
  return syncPagePanelBounds(
    { ...page, cells: nextCells },
    panelIdx,
    Math.max(1, dims.rows - 1),
    dims.cols
  );
}

export function insertGridCol(page: RawPopupPage, panelIdx: number, atCol: number): RawPopupPage {
  const dims = getPanelDimensions(page, panelIdx);
  const nextCells = page.cells.map((c) => {
    if (cellPanelIdx(c) !== panelIdx) return c;
    const cs = Math.max(1, c.col_span || 1);
    if (c.col >= atCol) return { ...c, col: c.col + 1 };
    if (c.col < atCol && c.col + cs > atCol) return { ...c, col_span: cs + 1 };
    return c;
  });
  return syncPagePanelBounds({ ...page, cells: nextCells }, panelIdx, dims.rows, dims.cols + 1);
}

export function deleteGridCol(page: RawPopupPage, panelIdx: number, atCol: number): RawPopupPage {
  const dims = getPanelDimensions(page, panelIdx);
  if (dims.cols <= 1) return page;
  const nextCells: RawPopupCell[] = [];
  for (const c of page.cells) {
    if (cellPanelIdx(c) !== panelIdx) {
      nextCells.push(c);
      continue;
    }
    const cs = Math.max(1, c.col_span || 1);
    if (c.col === atCol) {
      if (cs > 1) {
        nextCells.push({ ...c, col_span: cs - 1 });
      }
      continue;
    }
    if (c.col > atCol) {
      nextCells.push({ ...c, col: c.col - 1 });
      continue;
    }
    if (c.col < atCol && c.col + cs > atCol) {
      nextCells.push({ ...c, col_span: Math.max(1, cs - 1) });
      continue;
    }
    nextCells.push(c);
  }
  return syncPagePanelBounds(
    { ...page, cells: nextCells },
    panelIdx,
    dims.rows,
    Math.max(1, dims.cols - 1)
  );
}

// Row where a section header can go without cutting a merged cell: if atRow
// falls inside a row-span, move it to the row right after that span.
export function sectionInsertRow(page: RawPopupPage, panelIdx: number, atRow: number): number {
  let row = atRow;
  // Moving past one span can land inside a span of another column: repeat until stable.
  let moved = true;
  while (moved) {
    moved = false;
    for (const c of page.cells) {
      if (cellPanelIdx(c) !== panelIdx) continue;
      const end = c.row + Math.max(1, c.row_span || 1);
      if (c.row < row && end > row) {
        row = end;
        moved = true;
      }
    }
  }
  return row;
}

export function insertSectionHeaderRow(
  page: RawPopupPage,
  panelIdx: number,
  requestedRow: number,
  title: string
): RawPopupPage {
  const atRow = sectionInsertRow(page, panelIdx, requestedRow);
  const shifted = insertGridRow(page, panelIdx, atRow);
  const dims = getPanelDimensions(shifted, panelIdx);
  const hdrCell = makeTextCell(atRow, 0, title, {
    panelIdx,
    rowSpan: 1,
    colSpan: dims.cols,
    style: EDITOR_STYLE_PRESETS.header(),
  });
  return syncPagePanelBounds(
    { ...shifted, cells: [...shifted.cells, hdrCell] },
    panelIdx,
    dims.rows,
    dims.cols
  );
}

export function findFreeStatPairSlot(
  page: RawPopupPage,
  panelIdx: number,
  row: number,
  col: number
): { row: number; col: number } {
  const dims = getPanelDimensions(page, panelIdx);
  const startRow = Math.max(0, row);
  let startCol = Math.max(0, col);
  const curHit = findCoveringCell(page, panelIdx, startRow, startCol);
  if (curHit && curHit.cell.content.kind === 'bound_stat' && startCol > 0) {
    const leftHit = findCoveringCell(page, panelIdx, startRow, startCol - 1);
    if (leftHit && leftHit.cell.content.kind === 'text') {
      startCol = startCol - 1;
    }
  }
  const isCellFree = (r: number, c: number) => {
    const h = findCoveringCell(page, panelIdx, r, c);
    return !h || h.cell.content.kind === 'empty';
  };
  for (let r = startRow; r < dims.rows; r += 1) {
    if (isCellFree(r, startCol) && isCellFree(r, startCol + 1)) {
      return { row: r, col: startCol };
    }
  }
  return { row: Math.max(dims.rows, startRow), col: startCol };
}

export function insertStatPairAt(
  page: RawPopupPage,
  panelIdx: number,
  row: number,
  col: number,
  label: string,
  statKey: string
): RawPopupPage {
  const slot = findFreeStatPairSlot(page, panelIdx, row, col);
  let working = page;
  const dims = getPanelDimensions(working, panelIdx);
  const needRows = Math.max(dims.rows, slot.row + 1);
  const needCols = Math.max(dims.cols, slot.col + 2);
  if (needRows > dims.rows || needCols > dims.cols) {
    working = syncPagePanelBounds(working, panelIdx, needRows, needCols);
  }
  working = upsertCellAt(working, panelIdx, slot.row, slot.col, () =>
    makeTextCell(slot.row, slot.col, label, { panelIdx, style: EDITOR_STYLE_PRESETS.label() })
  );
  working = upsertCellAt(working, panelIdx, slot.row, slot.col + 1, () =>
    makeBoundStatCell(slot.row, slot.col + 1, statKey, {
      panelIdx,
      label,
      style: EDITOR_STYLE_PRESETS.stat(),
    })
  );
  return working;
}

export function buildBlankPage(index: number, title: string, rows = 8, cols = 6): RawPopupPage {
  return {
    id: `page_${index}_${Date.now().toString(36)}`,
    title,
    path: title,
    tab_id: index,
    rows,
    cols,
    cells: [],
  };
}

export function buildTemplatePopup(
  kind: PopupTemplateKind,
  customName?: string,
  lang: 'ru' | 'en' = 'ru'
): RawPopupLayout {
  const en = lang === 'en';
  const name =
    customName?.trim() ||
    (kind === 'blocks'
      ? (en ? 'My Working Popup' : 'Мой рабочий попап')
      : kind === 'table'
        ? (en ? 'Street Breakdown Table' : 'Таблица по улицам')
        : kind === 'matrix'
          ? (en ? 'Position Matrix' : 'Позиционная матрица')
          : (en ? 'New Popup' : 'Новый попап'));

  const pages: RawPopupPage[] = [];

  if (kind === 'blocks') {
    const cells: RawPopupCell[] = [
      makeTextCell(0, 0, en ? 'Summary' : 'Общие', { colSpan: 2, style: EDITOR_STYLE_PRESETS.header() }),
      makeTextCell(0, 3, en ? 'RFI by Position' : 'RFI по позициям', { colSpan: 2, style: EDITOR_STYLE_PRESETS.header() }),
    ];
    const colA: Array<[string, string, string | null, PopupColorRange[]?]> = [
      ['Hands', 'HANDS', 'count'],
      ['VPIP', 'VPIP', null],
      ['PFR', 'PFR', null],
      ['bb/100', 'BB_PER_100', 'bb_per_100', presetWinrateColorRanges()],
      ['EV bb/100', 'EV_BB_PER_100', 'ev_bb_per_100', presetWinrateColorRanges()],
      ['WWSF', 'WWSF', null],
      ['WTSD', 'WTSD', null],
      ['W$SD', 'WSD', null],
    ];
    colA.forEach(([lbl, key, metric, ranges], idx) => {
      const r = idx + 1;
      cells.push(makeTextCell(r, 0, lbl));
      cells.push(
        makeBoundStatCell(r, 1, key, {
          label: lbl,
          displayMetric: metric,
          style: {
            ...EDITOR_STYLE_PRESETS.stat(),
            color_ranges: ranges ?? [],
          },
        })
      );
    });
    const colB: Array<[string, string]> = [
      ['RFI Total', 'RFI'],
      ['EP (10m)', 'RFI_EP_10M'],
      ['EP1 (9m)', 'RFI_EP1'],
      ['EP2 (8m)', 'RFI_EP2'],
      ['MP (7m)', 'RFI_MP'],
      ['LJ (6m)', 'RFI_LJ'],
      ['HJ', 'RFI_HJ'],
      ['CO', 'RFI_CO'],
      ['BTN', 'RFI_BTN'],
      ['SB', 'RFI_SB'],
      ['HU (2m)', 'RFI_HU'],
    ];
    colB.forEach(([lbl, key], idx) => {
      const r = idx + 1;
      cells.push(makeTextCell(r, 3, lbl));
      cells.push(makeBoundStatCell(r, 4, key, { label: lbl }));
    });
    const overviewTitle = en ? 'Basic Overview' : 'Базовый обзор';
    pages.push({
      id: 'page_1',
      title: overviewTitle,
      path: overviewTitle,
      tab_id: 1,
      rows: 12,
      cols: 5,
      cells,
    });
  } else if (kind === 'table') {
    const cells: RawPopupCell[] = [
      makeTextCell(0, 0, en ? 'Street Grid (Custom)' : 'Таблица по улицам (своя)', {
        colSpan: 4,
        style: EDITOR_STYLE_PRESETS.header(),
      }),
      makeTextCell(1, 0, en ? 'Line' : 'Линия', { style: EDITOR_STYLE_PRESETS.header() }),
      makeTextCell(1, 1, 'Flop', { style: EDITOR_STYLE_PRESETS.header() }),
      makeTextCell(1, 2, 'Turn', { style: EDITOR_STYLE_PRESETS.header() }),
      makeTextCell(1, 3, 'River', { style: EDITOR_STYLE_PRESETS.header() }),
    ];
    for (let i = 0; i < 6; i += 1) {
      const r = i + 2;
      const lbl = en ? `Spot ${i + 1}` : `Спот ${i + 1}`;
      cells.push(makeTextCell(r, 0, lbl, { style: EDITOR_STYLE_PRESETS.label() }));
    }
    const streetsTitle = en ? 'Street Grid' : 'По улицам';
    pages.push({
      id: 'page_1',
      title: streetsTitle,
      path: streetsTitle,
      tab_id: 1,
      rows: 8,
      cols: 4,
      cells,
    });
  } else if (kind === 'matrix') {
    const positions = ['EP', 'EP1', 'EP2', 'MP', 'LJ', 'HJ', 'CO', 'BTN', 'SB', 'BB', 'HU'];
    const rfiKeys = ['RFI_EP_10M', 'RFI_EP1', 'RFI_EP2', 'RFI_MP', 'RFI_LJ', 'RFI_HJ', 'RFI_CO', 'RFI_BTN', 'RFI_SB', null, 'RFI_HU'];
    const cells: RawPopupCell[] = [
      makeTextCell(0, 0, en ? 'Positions' : 'Позиции', {
        colSpan: 12,
        style: EDITOR_STYLE_PRESETS.header(),
      }),
      makeTextCell(1, 0, en ? 'Position' : 'Позиция', { style: EDITOR_STYLE_PRESETS.header() }),
      makeTextCell(2, 0, 'RFI'),
    ];
    positions.forEach((pos, idx) => {
      const c = idx + 1;
      cells.push(makeTextCell(1, c, pos, { style: EDITOR_STYLE_PRESETS.header() }));
      const key = rfiKeys[idx];
      if (key) {
        cells.push(makeBoundStatCell(2, c, key, { label: `RFI ${pos}` }));
      }
    });
    for (let i = 0; i < 3; i += 1) {
      const r = i + 3;
      const lbl = en ? `Spot ${i + 1}` : `Спот ${i + 1}`;
      cells.push(makeTextCell(r, 0, lbl, { style: EDITOR_STYLE_PRESETS.label() }));
    }
    const posTitle = en ? 'Positions' : 'Позиции';
    pages.push({
      id: 'page_1',
      title: posTitle,
      path: posTitle,
      tab_id: 1,
      rows: 6,
      cols: 12,
      cells,
    });
  } else {
    pages.push(buildBlankPage(1, en ? 'Tab 1' : 'Вкладка 1', 8, 6));
  }

  return {
    source_format: 'custom',
    id: `custom_${Date.now().toString(36)}`,
    source_id: null,
    name,
    description: null,
    is_hud: false,
    was_encrypted: false,
    layout_version: 4,
    tabs_placement: 'top_left',
    pages,
  };
}

export function cleanCellStyleForSave(style: PopupCellStyle): PopupCellStyle {
  const ranges = (style.color_ranges ?? [])
    .filter((r) => Boolean((r.fg ?? '').trim()))
    .map((r) => ({
      from: r.from ?? null,
      to: r.to ?? null,
      fg: (r.fg ?? '#3ddc84').trim() || '#3ddc84',
    }));
  return {
    ...style,
    color_ranges: ranges,
  };
}

export function describeRawCellContent(
  content: RawCellKind,
  lang: 'ru' | 'en' = 'ru'
): string {
  switch (content.kind) {
    case 'empty':
      return lang === 'en' ? 'Empty' : 'Пусто';
    case 'text':
      return content.text || (lang === 'en' ? 'Text' : 'Текст');
    case 'bound_stat':
      return content.stat_key;
    case 'filter_stat':
      return content.filter_name || `H2N Filter #${content.filter_id}`;
    case 'expression_stat':
      return content.expression_name || `H2N Expr #${content.expression_id}`;
    case 'hands_counter':
      return content.filter_id === 0 ? 'HANDS' : `Hands #${content.filter_id}`;
    case 'badge':
      return content.text || content.name;
    case 'derived':
      return 'Derived cell';
    case 'postflop_diagram':
      return 'Postflop Diagram';
    case 'preflop_diagram':
      return 'Preflop Diagram';
    case 'system_stat':
      return 'System Stat';
    case 'notes_icon':
      return 'Notes';
  }
}

export const EDITOR_CLIPBOARD_KEY = 'h2n5_popup_editor_clipboard_v1';
const MAX_EDITOR_GRID_DIM = 200;

export interface EditorRangeClipboardItem {
  dr: number;
  dc: number;
  cell: RawPopupCell;
}

export interface EditorRangeClipboard {
  version: 1;
  width: number;
  height: number;
  cells: EditorRangeClipboardItem[];
  sourcePopupId?: number | null;
  sourcePopupName?: string | null;
}

let inMemoryRangeClipboard: EditorRangeClipboard | null = null;

function deepCloneCell(cell: RawPopupCell): RawPopupCell {
  return JSON.parse(JSON.stringify(cell)) as RawPopupCell;
}

export function saveEditorClipboard(clip: EditorRangeClipboard): void {
  inMemoryRangeClipboard = clip;
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      window.localStorage.setItem(EDITOR_CLIPBOARD_KEY, JSON.stringify(clip));
    }
  } catch {
    // Ignore quota/storage unavailability; in-memory clipboard remains active.
  }
}

export function loadEditorClipboard(): EditorRangeClipboard | null {
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      const raw = window.localStorage.getItem(EDITOR_CLIPBOARD_KEY);
      if (raw) {
        const parsed = JSON.parse(raw) as Partial<EditorRangeClipboard>;
        if (
          parsed &&
          parsed.version === 1 &&
          typeof parsed.width === 'number' &&
          typeof parsed.height === 'number' &&
          Array.isArray(parsed.cells)
        ) {
          inMemoryRangeClipboard = parsed as EditorRangeClipboard;
          return inMemoryRangeClipboard;
        }
      }
    }
  } catch {
    // Fallback to memory cache.
  }
  return inMemoryRangeClipboard;
}

export function expandRectToMergedBounds(
  page: RawPopupPage,
  panelIdx: number,
  rect: GridRect
): GridRect {
  const out: GridRect = {
    r0: rect.r0,
    c0: rect.c0,
    r1: rect.r1,
    c1: rect.c1,
  };
  let changed = true;
  while (changed) {
    changed = false;
    for (const c of page.cells) {
      if (cellPanelIdx(c) !== panelIdx) continue;
      const cr = cellRect(c);
      if (!rectsOverlap(cr, out)) continue;
      if (cr.r0 < out.r0) {
        out.r0 = cr.r0;
        changed = true;
      }
      if (cr.c0 < out.c0) {
        out.c0 = cr.c0;
        changed = true;
      }
      if (cr.r1 > out.r1) {
        out.r1 = cr.r1;
        changed = true;
      }
      if (cr.c1 > out.c1) {
        out.c1 = cr.c1;
        changed = true;
      }
    }
  }
  return out;
}

export function extractRangeClipboard(
  page: RawPopupPage,
  panelIdx: number,
  rect: GridRect,
  sourcePopupId?: number | null,
  sourcePopupName?: string | null
): EditorRangeClipboard {
  const bounds = expandRectToMergedBounds(page, panelIdx, rect);
  const height = Math.max(1, bounds.r1 - bounds.r0 + 1);
  const width = Math.max(1, bounds.c1 - bounds.c0 + 1);

  const cells: EditorRangeClipboardItem[] = [];
  for (const c of page.cells) {
    if (cellPanelIdx(c) !== panelIdx) continue;
    if (!rectsOverlap(cellRect(c), bounds)) continue;
    const cloned = deepCloneCell(c);
    cloned.row_span = Math.max(1, cloned.row_span || 1);
    cloned.col_span = Math.max(1, cloned.col_span || 1);
    cells.push({
      dr: c.row - bounds.r0,
      dc: c.col - bounds.c0,
      cell: cloned,
    });
  }
  return {
    version: 1,
    width,
    height,
    cells,
    sourcePopupId: sourcePopupId ?? null,
    sourcePopupName: sourcePopupName ?? null,
  };
}

export function clearRectCells(page: RawPopupPage, panelIdx: number, rect: GridRect): RawPopupPage {
  const bounds = expandRectToMergedBounds(page, panelIdx, rect);
  const nextCells = page.cells.filter((c) => {
    if (cellPanelIdx(c) !== panelIdx) return true;
    return !rectsOverlap(cellRect(c), bounds);
  });
  return { ...page, cells: nextCells };
}

export function pasteRangeClipboard(
  page: RawPopupPage,
  panelIdx: number,
  anchorRow: number,
  anchorCol: number,
  clip: EditorRangeClipboard,
  opts?: { styleOnly?: boolean }
): RawPopupPage {
  if (anchorRow >= MAX_EDITOR_GRID_DIM || anchorCol >= MAX_EDITOR_GRID_DIM) {
    return page;
  }
  const dims = getPanelDimensions(page, panelIdx);
  const fitHeight = Math.max(1, Math.min(clip.height, MAX_EDITOR_GRID_DIM - anchorRow));
  const fitWidth = Math.max(1, Math.min(clip.width, MAX_EDITOR_GRID_DIM - anchorCol));
  const needRows = Math.min(MAX_EDITOR_GRID_DIM, Math.max(dims.rows, anchorRow + fitHeight));
  const needCols = Math.min(MAX_EDITOR_GRID_DIM, Math.max(dims.cols, anchorCol + fitWidth));

  if (opts?.styleOnly) {
    let working = syncPagePanelBounds(page, panelIdx, needRows, needCols);
    const clipStyleAt = new Map<string, PopupCellStyle>();
    for (const item of clip.cells) {
      if (item.dr < 0 || item.dc < 0 || item.dr >= fitHeight || item.dc >= fitWidth) continue;
      const rs = Math.max(1, Math.min(item.cell.row_span || 1, fitHeight - item.dr));
      const cs = Math.max(1, Math.min(item.cell.col_span || 1, fitWidth - item.dc));
      const stCopy = JSON.parse(JSON.stringify(item.cell.style ?? {})) as PopupCellStyle;
      for (let r = 0; r < rs; r += 1) {
        for (let c = 0; c < cs; c += 1) {
          clipStyleAt.set(`${anchorRow + item.dr + r}:${anchorCol + item.dc + c}`, stCopy);
        }
      }
    }
    const nextCells = working.cells.map((cell) => {
      if (cellPanelIdx(cell) !== panelIdx) return cell;
      let matchedStyle: PopupCellStyle | undefined = clipStyleAt.get(`${cell.row}:${cell.col}`);
      if (!matchedStyle) {
        const rs = Math.max(1, cell.row_span || 1);
        const cs = Math.max(1, cell.col_span || 1);
        outer: for (let dr = 0; dr < rs; dr += 1) {
          for (let dc = 0; dc < cs; dc += 1) {
            const st = clipStyleAt.get(`${cell.row + dr}:${cell.col + dc}`);
            if (st) {
              matchedStyle = st;
              break outer;
            }
          }
        }
      }
      if (!matchedStyle) return cell;
      return {
        ...cell,
        style: { ...(cell.style ?? {}), ...JSON.parse(JSON.stringify(matchedStyle)) },
      };
    });
    for (const [key, st] of clipStyleAt.entries()) {
      if (isCellStyleDefaultEmpty(st)) continue;
      const [rs, cs] = key.split(':').map(Number);
      const covered = nextCells.some(
        (c) =>
          cellPanelIdx(c) === panelIdx &&
          rs >= c.row &&
          rs < c.row + Math.max(1, c.row_span || 1) &&
          cs >= c.col &&
          cs < c.col + Math.max(1, c.col_span || 1)
      );
      if (!covered) {
        nextCells.push(
          makeTextCell(rs, cs, '', {
            panelIdx,
            style: JSON.parse(JSON.stringify(st)) as PopupCellStyle,
          })
        );
      }
    }
    return { ...working, cells: nextCells };
  }

  const targetRect: GridRect = {
    r0: anchorRow,
    c0: anchorCol,
    r1: anchorRow + fitHeight - 1,
    c1: anchorCol + fitWidth - 1,
  };
  const keptCells = page.cells.filter((c) => {
    if (cellPanelIdx(c) !== panelIdx) return true;
    return !rectsOverlap(cellRect(c), targetRect);
  });
  for (const item of clip.cells) {
    if (item.dr < 0 || item.dc < 0 || item.dr >= fitHeight || item.dc >= fitWidth) continue;
    const cloned = deepCloneCell(item.cell);
    const destRow = anchorRow + item.dr;
    const destCol = anchorCol + item.dc;
    const rs = Math.max(1, Math.min(cloned.row_span || 1, fitHeight - item.dr));
    const cs = Math.max(1, Math.min(cloned.col_span || 1, fitWidth - item.dc));
    if (cloned.content.kind === 'empty' && isCellStyleDefaultEmpty(cloned.style)) continue;
    keptCells.push({
      ...cloned,
      panel_idx: panelIdx,
      row: destRow,
      col: destCol,
      row_span: rs,
      col_span: cs,
    });
  }
  return syncPagePanelBounds({ ...page, cells: keptCells }, panelIdx, needRows, needCols);
}

export function applyStyleToRect(
  page: RawPopupPage,
  panelIdx: number,
  rect: GridRect,
  patch: Partial<PopupCellStyle>
): RawPopupPage {
  const height = Math.max(1, rect.r1 - rect.r0 + 1);
  const width = Math.max(1, rect.c1 - rect.c0 + 1);
  if (height === 1 && width === 1) {
    return upsertCellAt(page, panelIdx, rect.r0, rect.c0, (prev) => {
      const base: RawPopupCell = prev
        ? { ...prev }
        : makeTextCell(rect.r0, rect.c0, '', {
            panelIdx,
            style: EDITOR_STYLE_PRESETS.label(),
          });
      return { ...base, style: { ...(base.style ?? {}), ...patch } };
    });
  }

  const nextCells: RawPopupCell[] = page.cells.map((c) => {
    if (cellPanelIdx(c) !== panelIdx) return c;
    if (!rectsOverlap(cellRect(c), rect)) return c;
    return { ...c, style: { ...(c.style ?? {}), ...patch } };
  });

  for (let r = rect.r0; r <= rect.r1; r += 1) {
    for (let c = rect.c0; c <= rect.c1; c += 1) {
      const covered = nextCells.some(
        (existing) =>
          cellPanelIdx(existing) === panelIdx &&
          r >= existing.row &&
          r < existing.row + Math.max(1, existing.row_span || 1) &&
          c >= existing.col &&
          c < existing.col + Math.max(1, existing.col_span || 1)
      );
      if (!covered) {
        nextCells.push(
          makeTextCell(r, c, '', {
            panelIdx,
            style: { ...EDITOR_STYLE_PRESETS.label(), ...patch },
          })
        );
      }
    }
  }
  return { ...page, cells: nextCells };
}

export function clonePageWithUniqueId(
  page: RawPopupPage,
  existingIds: Set<string>,
  nextTabNum: number
): RawPopupPage {
  const copy = JSON.parse(JSON.stringify(page)) as RawPopupPage;
  const baseRaw = (copy.id || `tab_${nextTabNum}`).replace(/[^A-Za-z0-9_-]+/g, '_');
  let candidate = baseRaw;
  let seq = 1;
  while (existingIds.has(candidate)) {
    candidate = `${baseRaw}_imp_${seq}`;
    seq += 1;
  }
  existingIds.add(candidate);
  copy.id = candidate;
  copy.tab_id = nextTabNum;
  return copy;
}
