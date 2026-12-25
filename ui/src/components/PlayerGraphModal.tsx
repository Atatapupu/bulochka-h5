import React, { useEffect, useMemo, useRef, useState } from 'react';
import { TrendingUp, UserCheck } from 'lucide-react';
import { api } from '../api/client';
import type {
  FilterSpec,
  PlayerGraphPointDto,
  PlayerGraphResponse,
  SubjectSpec,
} from '../api/types';
import { useI18n } from '../i18n';
import { useTheme, type UiTheme } from '../theme';
import { fmtDateCompact, fmtInt, fmtSigned } from '../utils/format';
import { Modal } from './Modal';

interface PlayerGraphModalProps {
  open: boolean;
  onClose: () => void;
  dbKey: string;
  dbIdentity?: string;
  subjectsRev?: number;
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  isSpinScope?: boolean;
  onPickSubject: () => void;
}

const GRAPH_PALETTE: Record<
  UiTheme,
  {
    net: string;
    ev: string;
    sd: string;
    nsd: string;
    bg: string;
    gridH: string;
    gridV: string;
    zero: string;
    tick: string;
    crosshair: string;
    tipBg: string;
    tipStroke: string;
    tipText: string;
  }
> = {
  dark: {
    net: '#3ddc84',
    ev: '#e8b873',
    sd: '#58a6ff',
    nsd: '#f2777a',
    bg: '#121518',
    gridH: 'rgba(255,255,255,0.06)',
    gridV: 'rgba(255,255,255,0.04)',
    zero: 'rgba(255,255,255,0.26)',
    tick: '#8a8880',
    crosshair: 'rgba(232,184,115,0.45)',
    tipBg: 'rgba(20, 23, 27, 0.94)',
    tipStroke: 'rgba(232, 184, 115, 0.35)',
    tipText: '#efebe4',
  },
  light: {
    net: '#15803d',
    ev: '#b86f12',
    sd: '#1d62b8',
    nsd: '#cf343e',
    bg: '#f7f5f0',
    gridH: 'rgba(23,25,28,0.08)',
    gridV: 'rgba(23,25,28,0.055)',
    zero: 'rgba(23,25,28,0.32)',
    tick: '#646a74',
    crosshair: 'rgba(184,111,18,0.52)',
    tipBg: 'rgba(255, 255, 255, 0.96)',
    tipStroke: 'rgba(184, 111, 18, 0.42)',
    tipText: '#17191c',
  },
  neon: {
    net: '#00f5a0',
    ev: '#00e5ff',
    sd: '#a855f7',
    nsd: '#ff3d81',
    bg: '#060913',
    gridH: 'rgba(120,165,255,0.1)',
    gridV: 'rgba(120,165,255,0.06)',
    zero: 'rgba(0,229,255,0.34)',
    tick: '#7c8db8',
    crosshair: 'rgba(0,229,255,0.55)',
    tipBg: 'rgba(11, 16, 34, 0.95)',
    tipStroke: 'rgba(0, 229, 255, 0.45)',
    tipText: '#edf3ff',
  },
  aqua: {
    net: '#4ce0a6',
    ev: '#85ced1',
    sd: '#64b5f6',
    nsd: '#f26d7d',
    bg: '#091013',
    gridH: 'rgba(133,206,209,0.1)',
    gridV: 'rgba(133,206,209,0.06)',
    zero: 'rgba(133,206,209,0.32)',
    tick: '#85a6a9',
    crosshair: 'rgba(133,206,209,0.52)',
    tipBg: 'rgba(15, 24, 28, 0.95)',
    tipStroke: 'rgba(133, 206, 209, 0.44)',
    tipText: '#eaf6f6',
  },
};

export const PlayerGraphModal: React.FC<PlayerGraphModalProps> = ({
  open,
  onClose,
  dbKey,
  dbIdentity,
  subjectsRev = 0,
  subject,
  subjectLabel,
  filter,
  isSpinScope = false,
  onPickSubject,
}) => {
  const { tr } = useI18n();
  const { theme } = useTheme();
  const LINE_COLORS = GRAPH_PALETTE[theme];
  const trRef = useRef(tr);
  trRef.current = tr;
  const isSpinFilter = Boolean(isSpinScope || filter?.game_formats?.includes('blast_spin'));
  const [unit, setUnit] = useState<'bb' | 'chips' | 'cash'>(isSpinFilter ? 'chips' : 'bb');
  const wasOpenRef = useRef(false);
  const prevSpinRef = useRef(isSpinFilter);
  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      return;
    }
    const justOpened = !wasOpenRef.current;
    const switchedToSpin = !prevSpinRef.current && isSpinFilter;
    const switchedFromSpin = prevSpinRef.current && !isSpinFilter;
    wasOpenRef.current = true;
    prevSpinRef.current = isSpinFilter;
    if (justOpened) {
      setUnit(isSpinFilter ? 'chips' : 'bb');
    } else if (switchedToSpin) {
      setUnit('chips');
    } else if (switchedFromSpin) {
      setUnit('bb');
    }
  }, [open, isSpinFilter]);
  const [showNet, setShowNet] = useState(true);
  const [showEv, setShowEv] = useState(true);
  const [showSd, setShowSd] = useState(true);
  const [showNsd, setShowNsd] = useState(true);

  const [data, setData] = useState<PlayerGraphResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const svgRef = useRef<SVGSVGElement | null>(null);
  const chartBoxRef = useRef<HTMLDivElement | null>(null);
  const [boxSize, setBoxSize] = useState<{ w: number; h: number }>({ w: 960, h: 480 });

  // Measure actual chart container size so the SVG fills the ENTIRE modal canvas cleanly (0 dead bottom space!)
  useEffect(() => {
    if (!open) return;
    const el = chartBoxRef.current;
    if (!el) return;
    const update = () => {
      const w = Math.max(260, Math.round(el.clientWidth - 16));
      const h = Math.max(240, Math.round(el.clientHeight - 16));
      setBoxSize((prev) => (prev.w === w && prev.h === h ? prev : { w, h }));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, [open]);

  const stableDb = dbIdentity ?? dbKey;
  const clearKey = `${stableDb}|${subjectsRev}|${JSON.stringify(subject)}|${JSON.stringify(filter ?? null)}`;
  const prevFetchScopeRef = useRef<string>('');

  useEffect(() => {
    if (!open) {
      prevFetchScopeRef.current = '';
      return;
    }
    const ac = new AbortController();
    const shouldBlank = prevFetchScopeRef.current !== clearKey;
    prevFetchScopeRef.current = clearKey;
    if (shouldBlank) {
      setData(null);
      setHoverIdx(null);
    }
    setLoading(true);
    setError(null);
    api
      .getPlayerGraph({ subject, filter, max_points: 500 }, ac.signal)
      .then((res) => {
        if (!ac.signal.aborted) setData(res);
      })
      .catch((err: unknown) => {
        if (ac.signal.aborted) return;
        setError(
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось построить график', 'Failed to load player graph')
        );
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoading(false);
      });
    return () => ac.abort();
  }, [open, dbKey, clearKey, subject, filter]);

  const W = boxSize.w;
  const H = boxSize.h;
  const PAD_L = 70;
  const PAD_R = 32;
  const PAD_T = 22;
  const PAD_B = 34;
  const plotW = Math.max(200, W - PAD_L - PAD_R);
  const plotH = Math.max(160, H - PAD_T - PAD_B);

  const valOf = (pt: PlayerGraphPointDto, k: 'net' | 'ev' | 'sd' | 'nsd'): number | null => {
    if (unit === 'bb') {
      return k === 'net' ? pt.net_bb : k === 'ev' ? pt.ev_bb : k === 'sd' ? pt.sd_bb : pt.nsd_bb;
    }
    if (unit === 'chips') {
      return k === 'net'
        ? (pt.net_chips ?? pt.net_cash)
        : k === 'ev'
          ? (pt.ev_chips ?? pt.ev_cash)
          : k === 'sd'
            ? (pt.sd_chips ?? pt.sd_cash)
            : (pt.nsd_chips ?? pt.nsd_cash);
    }
    return k === 'net' ? pt.net_cash : k === 'ev' ? pt.ev_cash : k === 'sd' ? pt.sd_cash : pt.nsd_cash;
  };

  const chart = useMemo(() => {
    const pts = data?.points ?? [];
    if (pts.length === 0) return null;
    const maxHand = Math.max(1, pts[pts.length - 1].hand_index);
    const evAvailable = !data?.ev_backfill_pending && pts.some((p) => valOf(p, 'ev') != null);

    let yMin = 0;
    let yMax = 0;
    for (const pt of pts) {
      if (showNet) {
        const v = valOf(pt, 'net');
        if (v != null) {
          if (v < yMin) yMin = v;
          if (v > yMax) yMax = v;
        }
      }
      if (showEv && evAvailable) {
        const v = valOf(pt, 'ev');
        if (v != null) {
          if (v < yMin) yMin = v;
          if (v > yMax) yMax = v;
        }
      }
      if (showSd) {
        const v = valOf(pt, 'sd');
        if (v != null) {
          if (v < yMin) yMin = v;
          if (v > yMax) yMax = v;
        }
      }
      if (showNsd) {
        const v = valOf(pt, 'nsd');
        if (v != null) {
          if (v < yMin) yMin = v;
          if (v > yMax) yMax = v;
        }
      }
    }
    const rawSpan = Math.max(1, yMax - yMin);
    const rawStep = rawSpan / 5;
    const pow10 = Math.pow(10, Math.floor(Math.log10(rawStep)));
    const norm = rawStep / pow10;
    const niceMult = norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 2.5 ? 2.5 : norm <= 5 ? 5 : 10;
    const step = niceMult * pow10;
    const lo = Math.floor((yMin - rawSpan * 0.04) / step) * step;
    const hi = Math.ceil((yMax + rawSpan * 0.04) / step) * step;

    const xOf = (handIdx: number) => PAD_L + (handIdx / maxHand) * plotW;
    const yOf = (val: number) => PAD_T + ((hi - val) / Math.max(1e-6, hi - lo)) * plotH;

    const buildPath = (key: 'net' | 'ev' | 'sd' | 'nsd') => {
      if (key === 'ev' && !evAvailable) return '';
      let started = false;
      const parts: string[] = [];
      for (const p of pts) {
        const v = valOf(p, key);
        if (v == null) continue;
        parts.push(`${started ? 'L' : 'M'}${xOf(p.hand_index).toFixed(1)},${yOf(v).toFixed(1)}`);
        started = true;
      }
      return parts.join(' ');
    };

    const yTicks: number[] = [];
    for (let v = lo; v <= hi + step * 0.01; v += step) {
      yTicks.push(Math.abs(v) < step * 1e-4 ? 0 : Math.round(v * 100) / 100);
    }

    const xTicks: number[] = [];
    const xCount = 5;
    for (let i = 0; i <= xCount; i++) {
      xTicks.push(Math.round((maxHand * i) / xCount));
    }

    return {
      pts,
      maxHand,
      lo,
      hi,
      evAvailable,
      zeroY: yOf(0),
      xOf,
      yOf,
      yTicks,
      xTicks,
      paths: {
        net: buildPath('net'),
        ev: buildPath('ev'),
        sd: buildPath('sd'),
        nsd: buildPath('nsd'),
      },
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data, unit, showNet, showEv, showSd, showNsd, W, H]);

  const sym = data ? data.currency_symbol : '$';
  const fmtVal = (v: number | null | undefined) => {
    if (v == null || !Number.isFinite(v)) return '--';
    const sign = v > 0 ? '+' : v < 0 ? '−' : '';
    const abs = Math.abs(v);
    if (unit === 'bb') {
      if (abs >= 1000) return `${sign}${fmtInt(abs)} bb`;
      return `${fmtSigned(v, abs >= 100 ? 0 : 1)} bb`;
    }
    if (unit === 'chips') {
      if (abs >= 10) return `${sign}${fmtInt(Math.round(abs))}`;
      return `${sign}${abs.toFixed(1)}`;
    }
    const num = abs >= 1000 ? fmtInt(abs) : abs.toFixed(abs >= 100 ? 0 : 2);
    return `${sign}${sym}${num}`;
  };

  const fmtHoverRate = (pt: PlayerGraphPointDto, k: 'net' | 'ev' | 'sd' | 'nsd') => {
    if (k === 'ev' && data?.ev_backfill_pending) return '--';
    const v = valOf(pt, k);
    if (v == null) return '--';
    const rawStr = fmtVal(v);
    if (pt.hand_index <= 0) return rawStr;
    if (unit === 'chips') {
      const rate = (v / pt.hand_index) * 100;
      return `${fmtSigned(rate, 1)} / 100 (${rawStr})`;
    }
    const bbVal =
      k === 'net' ? pt.net_bb : k === 'ev' ? pt.ev_bb : k === 'sd' ? pt.sd_bb : pt.nsd_bb;
    if (bbVal == null) return '--';
    const rate = (bbVal / pt.hand_index) * 100;
    return `${fmtSigned(rate, 1)} bb/100 (${rawStr})`;
  };

  const hoveredPt =
    chart && hoverIdx != null && hoverIdx >= 0 && hoverIdx < chart.pts.length
      ? chart.pts[hoverIdx]
      : null;

  const handlePointerMove = (e: React.PointerEvent<SVGSVGElement>) => {
    if (!chart || !svgRef.current) return;
    const svg = svgRef.current;
    const ctm = svg.getScreenCTM();
    if (!ctm) {
      setHoverIdx(null);
      return;
    }
    const pt = svg.createSVGPoint();
    pt.x = e.clientX;
    pt.y = e.clientY;
    const svgPt = pt.matrixTransform(ctm.inverse());
    // Strictly respect actual plot-area boundaries (never snap wildly when pointer is in margins)
    if (
      svgPt.x < PAD_L - 4 ||
      svgPt.x > W - PAD_R + 4 ||
      svgPt.y < PAD_T - 4 ||
      svgPt.y > H - PAD_B + 4
    ) {
      setHoverIdx(null);
      return;
    }
    const clampedX = Math.max(PAD_L, Math.min(W - PAD_R, svgPt.x));
    const targetHand = Math.max(0, Math.min(chart.maxHand, ((clampedX - PAD_L) / plotW) * chart.maxHand));
    // Binary search nearest hand_index
    let lo = 0;
    let hi = chart.pts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (chart.pts[mid].hand_index < targetHand) lo = mid + 1;
      else hi = mid;
    }
    if (
      lo > 0 &&
      Math.abs(chart.pts[lo - 1].hand_index - targetHand) <
        Math.abs(chart.pts[lo].hand_index - targetHand)
    ) {
      lo -= 1;
    }
    setHoverIdx(lo);
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="xl"
      noBodyPadding
      title={
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <TrendingUp size={16} style={{ color: 'var(--hero)' }} />
          <span>{tr('График результатов', 'Results Graph')}:</span>
          <span className="pd-badge gold">
            {subject.kind === 'all' ? tr('Вся база (пул)', 'All Hands (Pool)') : subjectLabel}
          </span>
        </div>
      }
      headerExtra={
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <button
            type="button"
            className="pd-btn sm"
            onClick={() => {
              onClose();
              onPickSubject();
            }}
          >
            <UserCheck size={13} />
            {tr('Сменить игрока', 'Switch Player')}
          </button>
          <div className="pd-seg" role="group" aria-label={tr('Единицы графика', 'Graph units')}>
            <button type="button" aria-pressed={unit === 'bb'} onClick={() => setUnit('bb')}>
              bb
            </button>
            <button type="button" aria-pressed={unit === 'chips'} onClick={() => setUnit('chips')}>
              {tr('Фишки (cEV)', 'Chips (cEV)')}
            </button>
            {sym !== '' ? (
              <button type="button" aria-pressed={unit === 'cash'} onClick={() => setUnit('cash')}>
                {sym}
              </button>
            ) : null}
          </div>
        </div>
      }
    >
      <div
        style={{
          display: 'flex',
          flexDirection: 'column',
          gap: 10,
          padding: 14,
          height: '100%',
          minHeight: 0,
          overflowY: 'auto',
        }}
      >
        {subject.kind === 'all' && data ? (
          <div
            style={{
              padding: '7px 12px',
              borderRadius: 8,
              background: 'var(--panel-2)',
              border: '1px solid var(--line)',
              color: 'var(--dim)',
              fontSize: 12,
              display: 'flex',
              flexWrap: 'wrap',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 10,
            }}
          >
            <span>
              {tr(
                `График поля (${fmtInt(data.total_hands)} раздач · ${fmtInt(data.seat_hands ?? data.total_hands)} игроко-мест): суммарный итог равен −сборы рума; синяя и красная расходятся за счёт вскрытий.`,
                `Field graph (${fmtInt(data.total_hands)} hands · ${fmtInt(data.seat_hands ?? data.total_hands)} seat-hands): total equals −room fees; blue & red legitimately diverge via showdowns.`
              )}
            </span>
          </div>
        ) : null}

        {/* KPI Summary Strip */}
        {data ? (
          <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(122px, 1fr))', gap: 8 }}>
            <div className="res-kpi-card">
              <small>{tr('Раздач', 'Hands')}</small>
              <b>{fmtInt(data.total_hands)}</b>
              {(() => {
                const rake = unit === 'bb' ? Math.abs(data.rake_bb) : Math.abs(data.rake_cash);
                const splash = unit === 'bb' ? (data.splash_bb ?? 0) : (data.splash_cash ?? 0);
                const fees = unit === 'bb' ? Math.abs(data.fees_bb ?? data.rake_bb) : Math.abs(data.fees_cash ?? data.rake_cash);
                const fmtAmt = (v: number) =>
                  unit === 'bb'
                    ? `${v >= 100 ? fmtInt(v) : v.toFixed(1)} bb`
                    : unit === 'chips'
                      ? fmtInt(Math.round(v))
                      : `${sym}${v >= 1000 ? fmtInt(v) : v.toFixed(v >= 100 ? 0 : 2)}`;
                const tourSuffix =
                  unit === 'chips' && (data.tournaments_count ?? 0) > 0
                    ? `${fmtInt(data.tournaments_count)} ${tr('турн.', 'games')} · `
                    : '';
                const feesText =
                  splash >= 0.05
                    ? `${tourSuffix}${tr('Сборы:', 'Fees:')} ${fmtAmt(fees)} (${tr('рейк', 'rake')} ${fmtAmt(rake)} + splash ${fmtAmt(splash)}) · ${Math.round(data.eval_ms)} ${tr('мс', 'ms')}`
                    : splash <= -0.05
                      ? `${tourSuffix}${tr('Сборы:', 'Fees:')} ${fmtAmt(fees)} (${tr('рейк', 'rake')} ${fmtAmt(rake)} − ${tr('дроп/кэшаут', 'drop/cashout')} ${fmtAmt(Math.abs(splash))}) · ${Math.round(data.eval_ms)} ${tr('мс', 'ms')}`
                      : `${tourSuffix}${tr('Рейк:', 'Rake:')} ${fmtAmt(rake)} · ${Math.round(data.eval_ms)} ${tr('мс', 'ms')}`;
                return (
                  <span className="res-kpi-sub-wrap" title={feesText}>
                    {feesText}
                  </span>
                );
              })()}
            </div>
            <div className="res-kpi-card" data-testid="graph-kpi-net" style={{ borderColor: showNet ? 'var(--hero-border)' : undefined }}>
              <small style={{ color: LINE_COLORS.net }}>{tr('Винрейт (зелёная)', 'Winrate (Green)')}</small>
              <b
                style={{
                  color:
                    (unit === 'chips'
                      ? (data.net_chips_per_game ?? data.chips_per_100 ?? data.net_chips ?? data.net_cash)
                      : (data.bb_per_100 ?? (unit === 'bb' ? data.net_bb : data.net_cash))) >= 0
                      ? 'var(--hero)'
                      : 'var(--a-allin)',
                }}
              >
                {unit === 'chips'
                  ? data.net_chips_per_game != null
                    ? `${fmtSigned(data.net_chips_per_game, 1)} / ${tr('игру', 'game')}`
                    : data.chips_per_100 != null
                      ? `${fmtSigned(data.chips_per_100, 1)} / 100`
                      : '--'
                  : data.bb_per_100 != null
                    ? `${fmtSigned(data.bb_per_100, 1)} bb/100`
                    : '--'}
              </b>
              <span>
                {unit === 'chips'
                  ? `${fmtVal(data.net_chips ?? data.net_cash)}${data.net_chips_per_game != null && data.chips_per_100 != null ? ` · ${fmtSigned(data.chips_per_100, 1)} / 100` : ''}`
                  : fmtVal(unit === 'bb' ? data.net_bb : data.net_cash)}
              </span>
            </div>
            <div className="res-kpi-card" data-testid="graph-kpi-ev" style={{ borderColor: showEv ? 'var(--accent-border)' : undefined }}>
              <small style={{ color: LINE_COLORS.ev }}>All-in EV</small>
              {(() => {
                const evHead = data.ev_backfill_pending
                  ? null
                  : unit === 'chips'
                    ? (data.cev_per_game ?? data.ev_chips_per_100 ?? data.ev_chips ?? data.ev_cash ?? null)
                    : (data.ev_bb_per_100 ?? (unit === 'bb' ? data.ev_bb : data.ev_cash) ?? null);
                return (
                  <b
                    style={{
                      color:
                        evHead == null
                          ? 'var(--faint)'
                          : evHead >= 0
                            ? 'var(--accent)'
                            : 'var(--a-allin)',
                    }}
                  >
                    {data.ev_backfill_pending
                      ? '--'
                      : unit === 'chips'
                        ? data.cev_per_game != null
                          ? `${fmtSigned(data.cev_per_game, 1)} ${tr('cEV/игру', 'cEV/game')}`
                          : data.ev_chips_per_100 != null
                            ? `${fmtSigned(data.ev_chips_per_100, 1)} / 100`
                            : '--'
                        : data.ev_bb_per_100 != null
                          ? `${fmtSigned(data.ev_bb_per_100, 1)} bb/100`
                          : '--'}
                  </b>
                );
              })()}
              <span>
                {data.ev_backfill_pending
                  ? tr('Пересчёт EV не завершён', 'EV backfill pending')
                  : unit === 'chips'
                    ? `${fmtVal(data.ev_chips ?? data.ev_cash)}${data.cev_per_game != null && data.ev_chips_per_100 != null ? ` · ${fmtSigned(data.ev_chips_per_100, 1)} / 100` : ''}`
                    : fmtVal(unit === 'bb' ? data.ev_bb : data.ev_cash)}
              </span>
            </div>
            <div className="res-kpi-card" data-testid="graph-kpi-sd" style={{ borderColor: showSd ? 'var(--info-border)' : undefined }}>
              <small style={{ color: LINE_COLORS.sd }}>{tr('Шоудаун', 'Showdown')}</small>
              <b>
                {unit === 'chips'
                  ? (data.sd_chips_per_100 != null ? `${fmtSigned(data.sd_chips_per_100, 1)} / 100` : '--')
                  : (data.sd_bb_per_100 != null ? `${fmtSigned(data.sd_bb_per_100, 1)} bb/100` : '--')}
              </b>
              <span>{fmtVal(unit === 'bb' ? data.sd_bb : unit === 'chips' ? (data.sd_chips ?? data.sd_cash) : data.sd_cash)}</span>
            </div>
            <div className="res-kpi-card" data-testid="graph-kpi-nsd" style={{ borderColor: showNsd ? 'var(--danger-border)' : undefined }}>
              <small style={{ color: LINE_COLORS.nsd }}>{tr('Без шоудауна', 'Non-SD')}</small>
              <b>
                {unit === 'chips'
                  ? (data.nsd_chips_per_100 != null ? `${fmtSigned(data.nsd_chips_per_100, 1)} / 100` : '--')
                  : (data.nsd_bb_per_100 != null ? `${fmtSigned(data.nsd_bb_per_100, 1)} bb/100` : '--')}
              </b>
              <span>{fmtVal(unit === 'bb' ? data.nsd_bb : unit === 'chips' ? (data.nsd_chips ?? data.nsd_cash) : data.nsd_cash)}</span>
            </div>
          </div>
        ) : null}

        {/* Interactive Legend Toggles + Live Hover Readout */}
        <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
          <div style={{ display: 'inline-flex', flexWrap: 'wrap', gap: 6 }}>
            {[
              { key: 'net', label: tr('Net Won', 'Net Won'), color: LINE_COLORS.net, on: showNet, toggle: () => setShowNet((v) => !v) },
              { key: 'ev', label: 'All-in EV', color: LINE_COLORS.ev, on: showEv, toggle: () => setShowEv((v) => !v) },
              { key: 'sd', label: tr('Шоудаун', 'Showdown'), color: LINE_COLORS.sd, on: showSd, toggle: () => setShowSd((v) => !v) },
              { key: 'nsd', label: tr('Без шоудауна', 'Non-SD'), color: LINE_COLORS.nsd, on: showNsd, toggle: () => setShowNsd((v) => !v) },
            ].map((item) => (
              <button
                key={item.key}
                type="button"
                className="pd-series-btn"
                aria-pressed={item.on}
                onClick={item.toggle}
                style={{
                  opacity: item.on ? 1 : 0.45,
                  borderColor: item.on ? item.color : 'var(--line)',
                }}
              >
                <span
                  style={{
                    width: 10,
                    height: 3,
                    borderRadius: 2,
                    background: item.color,
                    display: 'inline-block',
                  }}
                />
                {item.label}
              </button>
            ))}
          </div>

          {hoveredPt ? (
            <div style={{ display: 'inline-flex', flexWrap: 'wrap', gap: 10, fontSize: 12, fontVariantNumeric: 'tabular-nums' }}>
              <span className="dim">
                {tr('Рука', 'Hand')} <b style={{ color: 'var(--text)' }}>#{fmtInt(hoveredPt.hand_index)}</b>
                {hoveredPt.timestamp_utc > 0 ? ` · ${fmtDateCompact(hoveredPt.timestamp_utc)}` : ''}
              </span>
              {showNet ? <b style={{ color: LINE_COLORS.net }}>Net {fmtHoverRate(hoveredPt, 'net')}</b> : null}
              {showEv ? <b style={{ color: LINE_COLORS.ev }}>EV {fmtHoverRate(hoveredPt, 'ev')}</b> : null}
              {showSd ? <b style={{ color: LINE_COLORS.sd }}>SD {fmtHoverRate(hoveredPt, 'sd')}</b> : null}
              {showNsd ? <b style={{ color: LINE_COLORS.nsd }}>nSD {fmtHoverRate(hoveredPt, 'nsd')}</b> : null}
            </div>
          ) : (
            <span className="faint" style={{ fontSize: 11.5 }}>
              {tr('Наведите курсор на график для просмотра точки', 'Hover over the graph to inspect any hand')}
            </span>
          )}
        </div>

        {/* Crisp Full-Height Responsive SVG Chart (fills remaining modal height with 0 dead space) */}
        <div
          ref={chartBoxRef}
          style={{
            background: LINE_COLORS.bg,
            border: '1px solid var(--line)',
            borderRadius: 10,
            padding: '8px',
            flex: '1 1 0',
            minHeight: 280,
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
            overflow: 'hidden',
          }}
        >
          {loading ? (
            <div className="pd-empty">{tr('Построение графика...', 'Building results graph...')}</div>
          ) : error ? (
            <div className="pd-empty" style={{ color: 'var(--a-allin)' }}>{error}</div>
          ) : !chart || !data || data.total_hands === 0 ? (
            <div className="pd-empty">
              {tr('Нет раздач под текущие фильтры для построения графика.', 'No hands match the current filters.')}
            </div>
          ) : (
            <svg
              ref={svgRef}
              width={W}
              height={H}
              viewBox={`0 0 ${W} ${H}`}
              style={{ width: '100%', height: '100%', display: 'block', userSelect: 'none' }}
              onPointerMove={handlePointerMove}
              onPointerLeave={() => setHoverIdx(null)}
            >
              {/* Plot area hit-zone so crosshair cursor is strictly bounded to the chart */}
              <rect
                x={PAD_L}
                y={PAD_T}
                width={plotW}
                height={plotH}
                fill="transparent"
                style={{ cursor: 'crosshair' }}
              />
              {/* Horizontal grid lines & Y ticks */}
              {chart.yTicks.map((tv, idx) => {
                const y = chart.yOf(tv);
                return (
                  <g key={idx}>
                    <line
                      x1={PAD_L}
                      x2={W - PAD_R}
                      y1={y}
                      y2={y}
                      stroke={LINE_COLORS.gridH}
                      strokeWidth="1"
                    />
                    <text
                      x={PAD_L - 8}
                      y={y + 4}
                      textAnchor="end"
                      fill={LINE_COLORS.tick}
                      fontSize="11"
                      fontFamily="var(--font-mono)"
                    >
                      {unit === 'bb'
                        ? fmtSigned(tv, Math.abs(tv) >= 100 ? 0 : 1)
                        : unit === 'chips'
                          ? `${tv > 0 ? '+' : tv < 0 ? '−' : ''}${fmtInt(Math.round(Math.abs(tv)))}`
                          : `${tv < 0 ? '−' : ''}${sym}${Math.abs(tv).toFixed(Math.abs(tv) >= 100 ? 0 : 1)}`}
                    </text>
                  </g>
                );
              })}

              {/* Prominent Zero Baseline */}
              <line
                x1={PAD_L}
                x2={W - PAD_R}
                y1={chart.zeroY}
                y2={chart.zeroY}
                stroke={LINE_COLORS.zero}
                strokeDasharray="4 4"
                strokeWidth="1.2"
              />

              {/* X-Axis Hand Count Ticks */}
              {chart.xTicks.map((hv, idx) => {
                const x = chart.xOf(hv);
                return (
                  <g key={idx}>
                    <line
                      x1={x}
                      x2={x}
                      y1={PAD_T}
                      y2={H - PAD_B}
                      stroke={LINE_COLORS.gridV}
                      strokeWidth="1"
                    />
                    <text
                      x={x}
                      y={H - 12}
                      textAnchor={
                        idx === chart.xTicks.length - 1
                          ? 'end'
                          : idx === 0
                            ? 'start'
                            : 'middle'
                      }
                      fill={LINE_COLORS.tick}
                      fontSize="11"
                      fontFamily="var(--font-mono)"
                    >
                      {fmtInt(hv)}
                    </text>
                  </g>
                );
              })}

              {/* 4 Poker Curves */}
              {showSd ? (
                <path d={chart.paths.sd} fill="none" stroke={LINE_COLORS.sd} strokeWidth="1.7" strokeLinejoin="round" />
              ) : null}
              {showNsd ? (
                <path d={chart.paths.nsd} fill="none" stroke={LINE_COLORS.nsd} strokeWidth="1.7" strokeLinejoin="round" />
              ) : null}
              {showEv && chart.evAvailable && chart.paths.ev ? (
                <path d={chart.paths.ev} fill="none" stroke={LINE_COLORS.ev} strokeWidth="2.0" strokeLinejoin="round" />
              ) : null}
              {showNet ? (
                <path d={chart.paths.net} fill="none" stroke={LINE_COLORS.net} strokeWidth="2.3" strokeLinejoin="round" />
              ) : null}

              {/* Hover Crosshair, Dots & Strictly Clamped In-Chart Tooltip */}
              {hoveredPt ? (() => {
                const hx = chart.xOf(hoveredPt.hand_index);
                const tipW = 286;
                const rows: Array<{ label: string; val: string; color: string }> = [];
                if (showNet) rows.push({ label: 'Net', val: fmtHoverRate(hoveredPt, 'net'), color: LINE_COLORS.net });
                if (showEv) rows.push({ label: 'EV', val: fmtHoverRate(hoveredPt, 'ev'), color: LINE_COLORS.ev });
                if (showSd) rows.push({ label: 'SD', val: fmtHoverRate(hoveredPt, 'sd'), color: LINE_COLORS.sd });
                if (showNsd) rows.push({ label: 'nSD', val: fmtHoverRate(hoveredPt, 'nsd'), color: LINE_COLORS.nsd });
                const tipH = 26 + rows.length * 16 + 8;
                const preferRight = hx + 12 + tipW <= W - PAD_R - 4;
                const tipX = Math.max(
                  PAD_L + 4,
                  Math.min(W - PAD_R - tipW - 4, preferRight ? hx + 12 : hx - tipW - 12)
                );
                const hNet = valOf(hoveredPt, 'net');
                const hEv = chart.evAvailable ? valOf(hoveredPt, 'ev') : null;
                const hSd = valOf(hoveredPt, 'sd');
                const hNsd = valOf(hoveredPt, 'nsd');
                const anchorY = showNet && hNet != null
                  ? chart.yOf(hNet)
                  : showEv && hEv != null
                    ? chart.yOf(hEv)
                    : PAD_T + plotH * 0.35;
                const tipY = Math.max(
                  PAD_T + 4,
                  Math.min(H - PAD_B - tipH - 4, anchorY - tipH * 0.5)
                );
                return (
                  <g style={{ pointerEvents: 'none' }}>
                    <line
                      x1={hx}
                      x2={hx}
                      y1={PAD_T}
                      y2={H - PAD_B}
                      stroke={LINE_COLORS.crosshair}
                      strokeWidth="1"
                    />
                    {showSd && hSd != null ? (
                      <circle cx={hx} cy={chart.yOf(hSd)} r="3.5" fill={LINE_COLORS.sd} />
                    ) : null}
                    {showNsd && hNsd != null ? (
                      <circle cx={hx} cy={chart.yOf(hNsd)} r="3.5" fill={LINE_COLORS.nsd} />
                    ) : null}
                    {showEv && hEv != null ? (
                      <circle cx={hx} cy={chart.yOf(hEv)} r="4" fill={LINE_COLORS.ev} />
                    ) : null}
                    {showNet && hNet != null ? (
                      <circle cx={hx} cy={chart.yOf(hNet)} r="4.5" fill={LINE_COLORS.net} stroke={LINE_COLORS.bg} strokeWidth="1.5" />
                    ) : null}
                    <g transform={`translate(${tipX}, ${tipY})`}>
                      <rect
                        x={0}
                        y={0}
                        width={tipW}
                        height={tipH}
                        rx={7}
                        fill={LINE_COLORS.tipBg}
                        stroke={LINE_COLORS.tipStroke}
                        strokeWidth={1}
                      />
                      <text
                        x={10}
                        y={17}
                        fill={LINE_COLORS.tipText}
                        fontSize="11"
                        fontWeight="700"
                        style={{ fontFamily: 'var(--font-mono)' }}
                      >
                        #{fmtInt(hoveredPt.hand_index)}
                        {hoveredPt.timestamp_utc > 0 ? ` · ${fmtDateCompact(hoveredPt.timestamp_utc)}` : ''}
                      </text>
                      {rows.map((r, rIdx) => (
                        <g key={r.label} transform={`translate(10, ${34 + rIdx * 16})`}>
                          <text x={0} y={0} fill={r.color} fontSize="11" fontWeight="600">
                            {r.label}
                          </text>
                          <text
                            x={tipW - 20}
                            y={0}
                            textAnchor="end"
                            fill={r.color}
                            fontSize="11"
                            fontWeight="700"
                            style={{ fontFamily: 'var(--font-mono)' }}
                          >
                            {r.val}
                          </text>
                        </g>
                      ))}
                    </g>
                  </g>
                );
              })() : null}
            </svg>
          )}
        </div>
      </div>
    </Modal>
  );
};
