import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  LayoutGrid,
  RefreshCw,
  Save,
  Search,
  TrendingUp,
} from 'lucide-react';
import { api, formatSaveResearchError } from '../../api/client';
import type {
  FilterSpec,
  OpenHandFn,
  ResearchRunDetail,
  SpinAnalyticsReport,
  SpinGameRow,
  SpinStackBracketRow,
  SubjectSpec,
} from '../../api/types';
import { Modal } from '../Modal';
import { useI18n } from '../../i18n';
import { filtersStructurallyEqual, fmtDateCompact, fmtInt, fmtNum, fmtPct, fmtSigned, roomLabel } from '../../utils/format';

interface SpinReportPanelProps {
  visible?: boolean;
  dbKey: string;
  dbIdentity?: string;
  subjectReady?: boolean;
  totalHands?: number;
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  runFolders?: string[];
  loadedRun?: ResearchRunDetail | null;
  onConsumedLoadedRun?: () => void;
  onSavedRun?: (runId: number) => void;
  onOpenHand: OpenHandFn;
  onOpenGraph?: () => void;
  onOpenStarterSpinPopup?: () => Promise<void> | void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

type SpinSubView = 'multipliers' | 'buyins' | 'stacks' | 'games';

function fmtChipsSigned(v: number | null | undefined, digits = 1): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const sign = v > 0 ? '+' : v < 0 ? '−' : '';
  const abs = Math.abs(v);
  if (abs >= 1000) return `${sign}${fmtInt(Math.round(abs))}`;
  return `${sign}${abs.toFixed(digits)}`;
}

function fmtUsdSigned(v: number | null | undefined, digits = 2): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const sign = v > 0 ? '+' : v < 0 ? '−' : '';
  const abs = Math.abs(v);
  return `${sign}$${abs >= 1000 ? fmtInt(Math.round(abs)) : abs.toFixed(abs >= 100 ? 0 : digits)}`;
}

function fmtPrizeCell(cents: number | null | undefined, sym: string): string {
  if (cents == null || !Number.isFinite(cents)) return '--';
  const val = cents / 100;
  const s = sym || '$';
  if (cents % 100 === 0) return `${s}${fmtInt(val)}`;
  return `${s}${val.toFixed(2)}`;
}

export const SpinReportPanel: React.FC<SpinReportPanelProps> = ({
  visible = true,
  dbKey,
  dbIdentity,
  subjectReady = true,
  subject,
  subjectLabel,
  filter,
  runFolders = [],
  loadedRun = null,
  onConsumedLoadedRun,
  onSavedRun,
  onOpenHand,
  onOpenGraph,
  onOpenStarterSpinPopup,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const trRef = useRef(tr);
  trRef.current = tr;

  const [data, setData] = useState<SpinAnalyticsReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [savedMeta, setSavedMeta] = useState<{
    runId?: number | null;
    title?: string;
    createdAt?: number;
    dbSig?: string | null;
    isStale?: boolean;
  } | null>(null);
  const [computedSnap, setComputedSnap] = useState<{
    subject: SubjectSpec;
    subjectLabel: string;
    filter: FilterSpec;
    dbUuid: string | null;
    dbSig: string | null;
  } | null>(null);
  const [hydratedSubject, setHydratedSubject] = useState<{ spec: SubjectSpec; label: string } | null>(null);
  const hydratedFilterRef = useRef<{ has: boolean; value: FilterSpec | null }>({ has: false, value: null });
  const [saveModalOpen, setSaveModalOpen] = useState(false);
  const [saveTitle, setSaveTitle] = useState('');
  const [saveFolder, setSaveFolder] = useState('');
  const [subView, setSubView] = useState<SpinSubView>('multipliers');
  const [stackTableFilter, setStackTableFilter] = useState<'all' | '5-6max' | '4max' | '3max' | 'hu'>('all');
  const [gameSearch, setGameSearch] = useState('');
  const [openingPopup, setOpeningPopup] = useState(false);
  const seqRef = useRef(0);
  const activeAbortRef = useRef<AbortController | null>(null);
  const lastLoadedKeyRef = useRef<string>('');
  const skipAutoLoadRef = useRef<boolean>(false);

  const stableDb = dbIdentity ?? (dbKey ? dbKey.replace(/:[^:]*$/, '') : '');
  const scopeKey = useMemo(
    () => `${stableDb}|${JSON.stringify(subject)}|${JSON.stringify(filter ?? null)}`,
    [stableDb, subject, filter]
  );

  const localizePoolLabel = (lbl: string | undefined | null): string => {
    const trimmed = lbl?.trim() ?? '';
    if (!trimmed) return '';
    return trimmed === 'All Players' ? tr('Вся база (пул)', 'All Hands (Pool)') : trimmed;
  };
  const headerSubjectLabel =
    subject.kind === 'all' ? tr('Вся база (пул)', 'All Hands (Pool)') : subjectLabel;
  const effectiveSubject = hydratedSubject?.spec ?? subject;
  const effectiveSubjectLabel =
    effectiveSubject.kind === 'all'
      ? tr('Вся база (пул)', 'All Hands (Pool)')
      : localizePoolLabel(hydratedSubject?.label) ||
        localizePoolLabel(data?.subject_label) ||
        headerSubjectLabel;
  const targetPlayerId = effectiveSubject.kind === 'player' ? effectiveSubject.player_id : null;
  const targetAliasId = effectiveSubject.kind === 'alias' ? effectiveSubject.alias_id : null;

  const loadReport = useCallback(async () => {
    if (!dbKey || !subjectReady) {
      setData(null);
      setSavedMeta(null);
      setComputedSnap(null);
      setHydratedSubject(null);
      hydratedFilterRef.current = { has: false, value: null };
      return;
    }
    activeAbortRef.current?.abort();
    const ac = new AbortController();
    activeAbortRef.current = ac;
    const seq = ++seqRef.current;
    setHydratedSubject(null);
    hydratedFilterRef.current = { has: false, value: null };
    setLoading(true);
    setError(null);
    lastLoadedKeyRef.current = scopeKey;
    const snapSubject = subject;
    const snapSubjectLabel = headerSubjectLabel;
    try {
      const res = await api.getSpinReport(
        {
          subject: snapSubject,
          filter,
          max_games_listed: 200,
        },
        ac.signal
      );
      if (ac.signal.aborted || seq !== seqRef.current) return;
      const serverEffectiveFilter: FilterSpec = res.effective_filter ?? {
        ...(filter ?? {}),
        game_formats: ['blast_spin'],
      };
      setComputedSnap({
        subject: snapSubject,
        subjectLabel: res.subject_label?.trim() || snapSubjectLabel,
        filter: serverEffectiveFilter,
        dbUuid: res.db_uuid ?? null,
        dbSig: res.db_snapshot_sig ?? null,
      });
      setData(res);
      setSavedMeta(null);
    } catch (err: unknown) {
      if (ac.signal.aborted || seq !== seqRef.current) return;
      const msg =
        err instanceof Error
          ? err.message
          : trRef.current('Не удалось построить отчёт по Спинам', 'Failed to build Spin report');
      setError(msg);
    } finally {
      if (!ac.signal.aborted && seq === seqRef.current) {
        activeAbortRef.current = null;
        setLoading(false);
      }
    }
  }, [dbKey, subjectReady, scopeKey, subject, filter]);

  const loadReportRef = useRef(loadReport);
  loadReportRef.current = loadReport;

  useEffect(() => {
    if (!dbKey) {
      activeAbortRef.current?.abort();
      activeAbortRef.current = null;
      lastLoadedKeyRef.current = '';
      setData(null);
      setSavedMeta(null);
      setComputedSnap(null);
      setHydratedSubject(null);
      hydratedFilterRef.current = { has: false, value: null };
      setLoading(false);
      return;
    }
    if (!visible || !subjectReady) return;
    if (loadedRun?.kind === 'spin_report' || skipAutoLoadRef.current) {
      lastLoadedKeyRef.current = scopeKey;
      skipAutoLoadRef.current = false;
      return;
    }
    if (lastLoadedKeyRef.current === scopeKey) return;
    void loadReportRef.current();
  }, [visible, dbKey, subjectReady, scopeKey, loadedRun]);

  useEffect(() => {
    if (!loadedRun || loadedRun.kind !== 'spin_report') return;
    const rawPayload = loadedRun.payload as unknown as SpinAnalyticsReport | null;
    if (!rawPayload || typeof rawPayload.tournaments_count !== 'number' || !Array.isArray(rawPayload.by_multiplier)) {
      onConsumedLoadedRun?.();
      return;
    }
    activeAbortRef.current?.abort();
    activeAbortRef.current = null;
    seqRef.current += 1;
    skipAutoLoadRef.current = true;
    lastLoadedKeyRef.current = scopeKey;
    const params = (loadedRun.params ?? {}) as Record<string, unknown>;
    const savedSpec =
      params.subject && typeof params.subject === 'object'
        ? (params.subject as SubjectSpec)
        : subject;
    const savedLabel =
      rawPayload.subject_label?.trim() ||
      (typeof params.subject_label === 'string' ? params.subject_label.trim() : '') ||
      headerSubjectLabel;
    const rawSavedFilter =
      params.filter && typeof params.filter === 'object' ? (params.filter as FilterSpec) : null;
    hydratedFilterRef.current = {
      has: 'filter' in params,
      value: rawSavedFilter,
    };
    const restoredDbUuid =
      loadedRun.db_uuid ??
      rawPayload.db_uuid ??
      (typeof params.db_uuid === 'string' ? params.db_uuid : null);
    const restoredDbSig =
      loadedRun.db_snapshot_sig ??
      rawPayload.db_snapshot_sig ??
      (typeof params.db_snapshot_sig === 'string' ? params.db_snapshot_sig : null);
    setComputedSnap({
      subject: savedSpec,
      subjectLabel: savedLabel,
      filter: {
        ...(rawSavedFilter ?? {}),
        game_formats: ['blast_spin'],
      },
      dbUuid: restoredDbUuid,
      dbSig: restoredDbSig,
    });
    setError(null);
    setLoading(false);
    setHydratedSubject({ spec: savedSpec, label: savedLabel });
    setData(rawPayload);
    setSavedMeta({
      runId: loadedRun.run_id,
      title: loadedRun.title,
      createdAt: loadedRun.created_at,
      dbSig: restoredDbSig,
      isStale: loadedRun.is_stale,
    });
    onConsumedLoadedRun?.();
  }, [loadedRun, scopeKey, subject, headerSubjectLabel, onConsumedLoadedRun]);

  useEffect(() => {
    return () => {
      activeAbortRef.current?.abort();
      activeAbortRef.current = null;
    };
  }, []);

  const openSaveModal = () => {
    if (!data) return;
    setSaveTitle(savedMeta?.title?.trim() || tr(`Спины · ${effectiveSubjectLabel}`, `Spins · ${effectiveSubjectLabel}`));
    setSaveModalOpen(true);
  };

  const handleConfirmSave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!data || !saveTitle.trim()) return;
    setSaving(true);
    try {
      const saved = await api.saveResearchRun({
        title: saveTitle.trim(),
        kind: 'spin_report',
        folder: saveFolder.trim(),
        expected_db_uuid: computedSnap?.dbUuid ?? data.db_uuid ?? undefined,
        params: {
          subject: computedSnap?.subject ?? effectiveSubject,
          subject_label: computedSnap?.subjectLabel ?? effectiveSubjectLabel,
          filter: computedSnap?.filter ?? (hydratedFilterRef.current.has ? hydratedFilterRef.current.value : filter),
          eval_ms: data.eval_ms,
          db_uuid: computedSnap?.dbUuid ?? data.db_uuid ?? undefined,
          db_snapshot_sig: computedSnap?.dbSig ?? data.db_snapshot_sig ?? savedMeta?.dbSig ?? null,
        },
        payload: data as unknown as Record<string, unknown>,
      });
      setSavedMeta((prev) => ({
        runId: saved.run_id,
        title: saved.title,
        createdAt: saved.created_at,
        dbSig: saved.db_snapshot_sig ?? data.db_snapshot_sig ?? null,
        isStale: saved.is_stale ?? prev?.isStale ?? false,
      }));
      setSaveModalOpen(false);
      onNotify(
        'good',
        tr(
          `Отчёт «${saved.title}» сохранён мгновенно без пересчёта`,
          `Report "${saved.title}" saved instantly without recomputation`
        )
      );
      onSavedRun?.(saved.run_id);
    } catch (err: unknown) {
      onNotify('bad', formatSaveResearchError(err, tr));
    } finally {
      setSaving(false);
    }
  };

  const handleOpenStarterSpin = async () => {
    if (!onOpenStarterSpinPopup || openingPopup) return;
    setOpeningPopup(true);
    try {
      await onOpenStarterSpinPopup();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось открыть Starter Spin попап', 'Failed to open Starter Spin popup')
      );
    } finally {
      setOpeningPopup(false);
    }
  };

  const multLabel = (key: string, fallback: string): string => {
    if (key === 'unknown') return tr('Неизв.', 'Unknown');
    return fallback;
  };

  const hasFiveSixWay = Boolean(
    data &&
      ((data.five_six_way && data.five_six_way.hands > 0) ||
        data.stack_brackets.some((r) => r.table_state === '5-6max'))
  );

  const hasFourWay = Boolean(
    data &&
      ((data.four_way && data.four_way.hands > 0) ||
        data.stack_brackets.some((r) => r.table_state === '4max'))
  );

  useEffect(() => {
    if (stackTableFilter === '5-6max' && data && !hasFiveSixWay) {
      setStackTableFilter('all');
    } else if (stackTableFilter === '4max' && data && !hasFourWay) {
      setStackTableFilter('all');
    }
  }, [stackTableFilter, data, hasFiveSixWay, hasFourWay]);

  const phaseCards = useMemo(() => {
    if (!data) return [];
    const cards: { key: string; title: string; split: SpinAnalyticsReport['three_way'] }[] = [];
    if (data.five_six_way && data.five_six_way.hands > 0) {
      cards.push({
        key: '5-6way',
        title: tr('Фаза 5–6-max (5–6 игроков)', '5–6-Max Phase (5–6 players)'),
        split: data.five_six_way,
      });
    }
    if (data.four_way && data.four_way.hands > 0) {
      cards.push({
        key: '4way',
        title: tr('Фаза 4-max (4 игрока)', '4-Max Phase (4 players)'),
        split: data.four_way,
      });
    }
    cards.push(
      { key: '3way', title: tr('Фаза 3-max (3 игрока)', '3-Max Phase (3 players)'), split: data.three_way },
      { key: 'hu', title: tr('Фаза HU (2 игрока)', 'HU Phase (2 players)'), split: data.hu }
    );
    return cards;
  }, [data, tr]);

  const filteredBrackets = useMemo<SpinStackBracketRow[]>(() => {
    if (!data) return [];
    if (stackTableFilter === 'all') return data.stack_brackets;
    return data.stack_brackets.filter((r) => r.table_state === stackTableFilter);
  }, [data, stackTableFilter]);

  const openSampleHands = (label: string, uids: number[]) => {
    if (!uids || uids.length === 0) {
      onNotify('info', tr(`Для «${label}» нет привязанных раздач`, `No hands linked for "${label}"`));
      return;
    }
    onOpenHand(uids[0], uids, undefined, targetPlayerId, null, targetAliasId);
  };

  const handleOpenGame = (g: SpinGameRow) => {
    openSampleHands(`${roomLabel(g.room)} #${g.tournament_id}`, g.sample_hand_uids);
  };

  if (!dbKey) {
    return (
      <div className="pd-card" style={{ padding: 24 }}>
        <div className="pd-empty">{tr('Сначала откройте или создайте базу.', 'Open or create a database first.')}</div>
      </div>
    );
  }

  return (
    <div className="pots-scroll-root">
      <div className="pots-stack">
        {/* Header Bar */}
        <section className="pd-card pots-header-card">
          <div className="pots-top-bar">
            <div className="pots-title-group">
              <h3 className="pots-title" style={{ margin: 0 }}>
                {tr('Аналитика Спинов (Spin & Go / Spin&Gold / Twister / BLAST)', 'Spins Analytics (Spin & Go / Spin&Gold / Twister / BLAST)')}
              </h3>
              <span
                className="pd-badge gold"
                title={effectiveSubjectLabel}
                style={{
                  maxWidth: 300,
                  overflow: 'hidden',
                  textOverflow: 'ellipsis',
                  whiteSpace: 'nowrap',
                  display: 'inline-block',
                }}
              >
                {effectiveSubjectLabel}
              </span>
              {data ? (
                <span className="dim" style={{ fontSize: 11.5, fontVariantNumeric: 'tabular-nums' }}>
                  {Math.round(data.eval_ms)} {tr('мс', 'ms')}
                </span>
              ) : null}
              {savedMeta ? (
                <span className="pd-badge" data-testid="spin-saved-badge" style={{ fontSize: 10.5 }}>
                  {tr('Сохранено', 'Saved')}
                  {savedMeta.createdAt ? ` · ${fmtDateCompact(savedMeta.createdAt)}` : ''}
                </span>
              ) : null}
              {data &&
              computedSnap &&
              !filtersStructurallyEqual(computedSnap.filter, {
                ...(filter ?? {}),
                game_formats: ['blast_spin'],
              }) ? (
                <span
                  className="pd-badge"
                  data-testid="spin-filter-mismatch-badge"
                  title={tr(
                    'Фильтр в шапке изменился после расчёта отчёта по Спинам — сохранение фиксирует исходный фильтр расчёта',
                    'Header filter changed since this Spin report was computed — saving preserves the original filter'
                  )}
                  style={{
                    fontSize: 10.5,
                    borderColor: 'rgba(245, 179, 66, 0.55)',
                    color: '#f5b342',
                    background: 'rgba(245, 179, 66, 0.12)',
                  }}
                >
                  {tr('Фильтр изменён', 'Filter changed')}
                </span>
              ) : null}
              {savedMeta?.isStale ? (
                <span
                  className="pd-badge"
                  data-testid="spin-stale-badge"
                  style={{
                    fontSize: 10.5,
                    borderColor: 'rgba(245, 179, 66, 0.55)',
                    color: '#f5b342',
                    background: 'rgba(245, 179, 66, 0.12)',
                  }}
                >
                  {tr('База обновилась', 'DB updated')}
                </span>
              ) : null}
            </div>

            <div className="pots-actions-group">
              <button
                type="button"
                className="pd-btn sm"
                onClick={() => void loadReport()}
                disabled={loading}
              >
                <RefreshCw size={13} className={loading ? 'pd-spin' : undefined} />
                {tr('Обновить', 'Refresh')}
              </button>
              <button
                type="button"
                className="pd-btn sm"
                data-testid="spin-save-report-btn"
                disabled={loading || saving || !data}
                onClick={openSaveModal}
                title={tr('Сохранить готовый снимок в «Отчёты и скрипты» без пересчёта', 'Save computed snapshot to Reports & Scripts without recomputing')}
              >
                <Save size={13} />
                {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить отчёт', 'Save Report')}
              </button>
              {onOpenGraph ? (
                <button
                  type="button"
                  className="pd-btn sm"
                  onClick={onOpenGraph}
                >
                  <TrendingUp size={13} />
                  {tr('График cEV', 'cEV Graph')}
                </button>
              ) : null}
              {onOpenStarterSpinPopup ? (
                <button
                  type="button"
                  className="pd-btn sm gold"
                  onClick={() => void handleOpenStarterSpin()}
                  disabled={openingPopup}
                >
                  <LayoutGrid size={13} />
                  {tr('Попап Starter Spin', 'Starter Spin Popup')}
                </button>
              ) : null}
            </div>
          </div>

          {data?.is_pool_mode ? (
            <div className="pots-spot-line-banner">
              <span>
                {tr(
                  'Выбран пул «Вся база»: сумма фишек всех участников равна 0, поэтому cEV/турнир и $ ROI скрыты (--). Выберите Hero или игрока в шапке для личного cEV и ROI; ниже показаны объём и префлоп-частоты пула по стекам.',
                  'Pool scope selected: zero-sum chips across all seats mean player cEV/game and $ ROI are "--". Select Hero or a player above for personal cEV/ROI; pool stack-bracket frequencies remain accurate below.'
                )}
              </span>
            </div>
          ) : null}
        </section>

        {error ? (
          <div className="pd-card" style={{ padding: 14, color: 'var(--a-allin)' }}>
            {error}
          </div>
        ) : null}

        {loading && !data ? (
          <div className="pd-card" style={{ padding: 28 }}>
            <div className="pd-empty">{tr('Считаем cEV, множители и $ ROI по Спинам...', 'Computing Spin cEV, multipliers & $ ROI...')}</div>
          </div>
        ) : data && data.total_hands === 0 ? (
          <div className="pd-card" style={{ padding: 28 }}>
            <div className="pd-empty">
              {tr(
                'В текущей выборке нет раздач формата Спинов (Spin & Go / Spin&Gold / Twister / BLAST). Проверьте фильтры сверху или выберите базу со Спинами.',
                'No Spin hands (Spin & Go / Spin&Gold / Twister / BLAST) match the current filters.'
              )}
            </div>
          </div>
        ) : data ? (
          <>
            {/* KPI Strip (NO medians — Mean, Sum, n, sigma, Min..Max only) */}
            <section className="spin-kpi-grid" aria-label={tr('Ключевые показатели Спинов', 'Spin KPIs')}>
              <div className="pots-kpi-card">
                <span className="pots-kpi-label">{tr('Турниры', 'Tournaments')}</span>
                <b className="pots-kpi-val">{fmtInt(data.tournaments_count, lang)}</b>
                <span className="dim" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                  {fmtInt(data.total_hands, lang)}{' '}
                  {data.is_pool_mode ? tr('игрок-рук', 'player-hands') : tr('раздач', 'hands')}
                  {data.hands_per_game_mean != null
                    ? ` · ${fmtNum(data.hands_per_game_mean, 1)}${
                        data.is_pool_mode
                          ? `/${tr('турнир', 'game')} (${tr('зап.', 'rows')})`
                          : `/${tr('игру', 'g')}`
                      }`
                    : ''}
                </span>
              </div>

              <div className="pots-kpi-card" style={{ borderColor: 'var(--accent-border)' }}>
                <span className="pots-kpi-label" style={{ color: 'var(--accent)' }}>
                  {tr('cEV / турнир', 'cEV / game')}
                </span>
                <b
                  className="pots-kpi-val"
                  style={{
                    color:
                      data.cev_per_game == null
                        ? 'var(--dim)'
                        : data.cev_per_game >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtChipsSigned(data.cev_per_game, 1)}
                </b>
                <span className="dim" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                  {data.cev_std_dev != null ? `±${fmtInt(Math.round(data.cev_std_dev), lang)} σ` : '--'}
                  {data.cev_min != null && data.cev_max != null
                    ? ` · ${fmtChipsSigned(data.cev_min, 0)}..${fmtChipsSigned(data.cev_max, 0)}`
                    : ''}
                </span>
              </div>

              <div className="pots-kpi-card">
                <span className="pots-kpi-label">{tr('Фишки / турнир', 'Chips / game')}</span>
                <b
                  className="pots-kpi-val"
                  style={{
                    color:
                      data.net_chips_per_game == null
                        ? 'var(--dim)'
                        : data.net_chips_per_game >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtChipsSigned(data.net_chips_per_game, 1)}
                </b>
                <span className="dim" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                  {tr('EV разн.:', 'EV diff:')} {fmtChipsSigned(data.ev_diff_per_game, 1)}
                </span>
              </div>

              <div className="pots-kpi-card">
                <span className="pots-kpi-label">cEV / 100</span>
                <b
                  className="pots-kpi-val"
                  style={{
                    color:
                      data.ev_chips_per_100 == null
                        ? 'var(--dim)'
                        : data.ev_chips_per_100 >= 0
                          ? 'var(--accent)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtChipsSigned(data.ev_chips_per_100, 1)}
                </b>
                <span className="dim" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                  {tr('Факт:', 'Actual:')} {fmtChipsSigned(data.chips_per_100, 1)} / 100
                </span>
              </div>

              <div className="pots-kpi-card">
                <span className="pots-kpi-label">$ ROI / ITM</span>
                <b
                  className="pots-kpi-val"
                  style={{
                    color:
                      data.financial.roi_pct == null
                        ? 'var(--dim)'
                        : data.financial.roi_pct >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {data.financial.roi_pct != null ? `${fmtSigned(data.financial.roi_pct, 1)}%` : '--'}
                </b>
                <span
                  className="dim"
                  style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}
                  title={tr(
                    'Финансовый ROI и ITM считаются только по турнирам с полным итогом места/выплаты (GG Tournament Summaries или iPoker XML)',
                    'Financial ROI and ITM require complete tournament finish records (GG Tournament Summaries or iPoker XML)'
                  )}
                >
                  {data.financial.full_results_matched > 0
                    ? `ITM ${fmtPct(data.financial.itm_pct, 1)} · ${tr('Поб.', 'Win')} ${fmtPct(data.financial.win_pct, 1)} (${fmtUsdSigned(data.financial.net_profit_usd)})`
                    : tr('Нужны файлы итогов турнира с занятым местом', 'Needs tournament summary files with finish positions')}
                </span>
              </div>

              <div className="pots-kpi-card">
                <span className="pots-kpi-label">{tr('Итог фишек (Net / EV)', 'Total Chips (Net / EV)')}</span>
                <b className="pots-kpi-val">
                  {data.is_pool_mode ? '--' : fmtChipsSigned(data.total_net_chips, 0)}
                </b>
                <span className="dim" style={{ fontSize: 11, fontVariantNumeric: 'tabular-nums' }}>
                  EV: {data.is_pool_mode ? '--' : fmtChipsSigned(data.total_ev_chips, 0)}
                </span>
              </div>
            </section>

            {/* 4-max (when present) vs 3-max vs HU Split Cards */}
            <section
              className={phaseCards.length >= 3 ? 'spin-phase-grid spin-phase-grid-3' : 'spin-phase-grid'}
              aria-label={tr('Разбивка 3-max и HU', '3-max vs HU Split')}
            >
              {phaseCards.map((item) => (
                <div key={item.key} className="pd-card spin-phase-card">
                  <div className="spin-phase-head">
                    <span style={{ fontWeight: 700, fontSize: 13 }}>{item.title}</span>
                    <span className="pd-badge">
                      {fmtInt(item.split.hands, lang)}{' '}
                      {data.is_pool_mode ? tr('игрок-рук', 'player-hands') : tr('раздач', 'hands')}
                    </span>
                  </div>
                  <div className="spin-phase-metrics">
                    <div>
                      <small className="dim">{tr('cEV / турнир', 'cEV / game')}</small>
                      <b
                        style={{
                          color:
                            item.split.cev_per_game == null
                              ? 'var(--faint)'
                              : item.split.cev_per_game >= 0
                                ? 'var(--hero)'
                                : 'var(--a-allin)',
                        }}
                      >
                        {fmtChipsSigned(item.split.cev_per_game, 1)}
                      </b>
                    </div>
                    <div>
                      <small className="dim">cEV / 100</small>
                      <b>{fmtChipsSigned(item.split.ev_chips_per_100, 1)}</b>
                    </div>
                    <div>
                      <small className="dim">{tr('Факт / 100', 'Net / 100')}</small>
                      <b>{fmtChipsSigned(item.split.chips_per_100, 1)}</b>
                    </div>
                    <div>
                      <small className="dim">EV bb / 100</small>
                      <b>{item.split.ev_bb_per_100 != null ? fmtSigned(item.split.ev_bb_per_100, 1) : '--'}</b>
                    </div>
                  </div>
                </div>
              ))}
            </section>

            {/* Sub-view Switcher */}
            <section className="pd-card pots-section-card">
              <div className="pots-section-head">
                <div className="pd-seg" role="tablist" aria-label={tr('Разбивка Спинов', 'Spin breakdown')}>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={subView === 'multipliers'}
                    aria-pressed={subView === 'multipliers'}
                    onClick={() => setSubView('multipliers')}
                  >
                    {tr('Множители', 'Multipliers')} ({data.by_multiplier.length})
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={subView === 'buyins'}
                    aria-pressed={subView === 'buyins'}
                    onClick={() => setSubView('buyins')}
                  >
                    {tr('Бай-ины', 'Buy-ins')} ({data.by_buyin.length})
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={subView === 'stacks'}
                    aria-pressed={subView === 'stacks'}
                    onClick={() => setSubView('stacks')}
                  >
                    {tr('Глубина стека', 'Stack Depth')} ({data.stack_brackets.length})
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={subView === 'games'}
                    aria-pressed={subView === 'games'}
                    onClick={() => setSubView('games')}
                  >
                    {tr('Турниры', 'Tournaments')} ({fmtInt(data.tournaments_count)})
                  </button>
                </div>

                {subView === 'games' && !data.is_pool_mode ? (
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                    {data.tournaments_count > data.games.length ? (
                      <span className="pd-badge gold" data-testid="spin-games-truncated-badge" style={{ fontSize: 11 }}>
                        {tr(
                          `Показаны последние ${fmtInt(data.games.length)} из ${fmtInt(data.tournaments_count)}`,
                          `Showing latest ${fmtInt(data.games.length)} of ${fmtInt(data.tournaments_count)}`
                        )}
                      </span>
                    ) : null}
                    {data.games.length > 0 || gameSearch.trim() ? (
                      <div style={{ position: 'relative', width: 205, display: 'inline-flex', alignItems: 'center' }}>
                        <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                        <input
                          className="pd-input xs"
                          data-testid="spin-games-search"
                          style={{ width: '100%', paddingLeft: 24, height: 27 }}
                          value={gameSearch}
                          onChange={(e) => setGameSearch(e.target.value)}
                          placeholder={tr('Турнир #ID, рум, множ…', 'Tournament #ID, room, mult…')}
                        />
                      </div>
                    ) : null}
                  </div>
                ) : null}

                {subView === 'stacks' ? (
                  <div className="pd-seg" role="group" aria-label={tr('Размер стола', 'Table state')}>
                    <button
                      type="button"
                      aria-pressed={stackTableFilter === 'all'}
                      onClick={() => setStackTableFilter('all')}
                    >
                      {tr('Все', 'All')}
                    </button>
                    {hasFiveSixWay ? (
                      <button
                        type="button"
                        aria-pressed={stackTableFilter === '5-6max'}
                        onClick={() => setStackTableFilter('5-6max')}
                      >
                        5-6max
                      </button>
                    ) : null}
                    {hasFourWay ? (
                      <button
                        type="button"
                        aria-pressed={stackTableFilter === '4max'}
                        onClick={() => setStackTableFilter('4max')}
                      >
                        4-max
                      </button>
                    ) : null}
                    <button
                      type="button"
                      aria-pressed={stackTableFilter === '3max'}
                      onClick={() => setStackTableFilter('3max')}
                    >
                      3-max
                    </button>
                    <button
                      type="button"
                      aria-pressed={stackTableFilter === 'hu'}
                      onClick={() => setStackTableFilter('hu')}
                    >
                      HU
                    </button>
                  </div>
                ) : null}
              </div>

              {/* Multipliers Table */}
              {subView === 'multipliers' ? (
                <div className="pots-table-wrap">
                  <table className="pd-table pots-table">
                    <thead>
                      <tr>
                        <th>{tr('Множитель', 'Multiplier')}</th>
                        <th className="num">{tr('Турниры', 'Games')}</th>
                        <th className="num">{tr('Доля %', 'Share %')}</th>
                        <th className="num">{data.is_pool_mode ? tr('Игрок-рук', 'Player-hands') : tr('Раздач', 'Hands')}</th>
                        <th className="num">{tr('cEV / игру', 'cEV / game')}</th>
                        <th className="num">{tr('Фишки / игру', 'Chips / game')}</th>
                        <th className="num">{tr('Побед %', 'Win %')}</th>
                        <th className="num">$ ROI</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.by_multiplier.length === 0 ? (
                        <tr>
                          <td colSpan={8} className="pd-empty">
                            {data.is_pool_mode
                              ? tr('Выберите Hero или игрока для разбивки турниров по множителям.', 'Select a player to inspect multiplier results.')
                              : tr('Нет данных по множителям.', 'No multiplier data.')}
                          </td>
                        </tr>
                      ) : (
                        data.by_multiplier.map((row) => (
                          <tr key={row.key}>
                            <td>
                              <span className={row.key !== 'unknown' ? 'pd-badge gold' : 'pd-badge'}>
                                {multLabel(row.key, row.label)}
                              </span>
                            </td>
                            <td className="num">{fmtInt(row.tournaments, lang)}</td>
                            <td className="num">{fmtPct(row.share_pct, 1)}</td>
                            <td className="num">{fmtInt(row.hands, lang)}</td>
                            <td
                              className="num"
                              style={{
                                fontWeight: 700,
                                color:
                                  row.cev_per_game == null
                                    ? undefined
                                    : row.cev_per_game >= 0
                                      ? 'var(--hero)'
                                      : 'var(--a-allin)',
                              }}
                            >
                              {fmtChipsSigned(row.cev_per_game, 1)}
                            </td>
                            <td className="num">{fmtChipsSigned(row.net_chips_per_game, 1)}</td>
                            <td className="num">{fmtPct(row.win_pct, 1)}</td>
                            <td
                              className="num"
                              style={{
                                color:
                                  row.roi_pct == null
                                    ? undefined
                                    : row.roi_pct >= 0
                                      ? 'var(--hero)'
                                      : 'var(--a-allin)',
                              }}
                            >
                              {row.roi_pct != null ? `${fmtSigned(row.roi_pct, 1)}%` : '--'}
                            </td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              ) : null}

              {/* Buy-ins Table */}
              {subView === 'buyins' ? (
                <div className="pots-table-wrap">
                  <table className="pd-table pots-table">
                    <thead>
                      <tr>
                        <th>{tr('Бай-ин', 'Buy-in')}</th>
                        <th className="num">{tr('Турниры', 'Games')}</th>
                        <th className="num">{data.is_pool_mode ? tr('Игрок-рук', 'Player-hands') : tr('Раздач', 'Hands')}</th>
                        <th className="num">{tr('cEV / игру', 'cEV / game')}</th>
                        <th className="num">{tr('Фишки / игру', 'Chips / game')}</th>
                        <th className="num">{tr('Итогов (summary)', 'Full Summaries')}</th>
                        <th className="num">$ ROI</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.by_buyin.length === 0 ? (
                        <tr>
                          <td colSpan={7} className="pd-empty">
                            {data.is_pool_mode
                              ? tr('Выберите игрока для разбивки по бай-инам.', 'Select a player to inspect buy-in breakdown.')
                              : tr('Нет данных по бай-инам.', 'No buy-in data.')}
                          </td>
                        </tr>
                      ) : (
                        data.by_buyin.map((row, idx) => (
                          <tr key={`${row.buyin_currency}_${row.buyin_cents}_${idx}`}>
                            <td>
                              <b>{row.buyin_cents <= 0 ? tr('Неизв.', 'Unknown') : row.label}</b>
                            </td>
                            <td className="num">{fmtInt(row.tournaments, lang)}</td>
                            <td className="num">{fmtInt(row.hands, lang)}</td>
                            <td
                              className="num"
                              style={{
                                fontWeight: 700,
                                color:
                                  row.cev_per_game == null
                                    ? undefined
                                    : row.cev_per_game >= 0
                                      ? 'var(--hero)'
                                      : 'var(--a-allin)',
                              }}
                            >
                              {fmtChipsSigned(row.cev_per_game, 1)}
                            </td>
                            <td className="num">{fmtChipsSigned(row.net_chips_per_game, 1)}</td>
                            <td className="num">{fmtInt(row.full_results_matched, lang)}</td>
                            <td
                              className="num"
                              style={{
                                color:
                                  row.roi_pct == null
                                    ? undefined
                                    : row.roi_pct >= 0
                                      ? 'var(--hero)'
                                      : 'var(--a-allin)',
                              }}
                            >
                              {row.roi_pct != null ? `${fmtSigned(row.roi_pct, 1)}%` : '--'}
                            </td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              ) : null}

              {/* Stack Depth Brackets Table */}
              {subView === 'stacks' ? (
                <div className="pots-table-wrap">
                  <table className="pd-table pots-table">
                    <thead>
                      <tr>
                        <th>{tr('Стол / Позиция', 'Table / Pos')}</th>
                        <th>{tr('Эфф. стек', 'Eff Stack')}</th>
                        <th className="num">{tr('Случаев', 'Opps')}</th>
                        <th className="num">Fold %</th>
                        <th className="num">Limp / Call %</th>
                        <th className="num">Raise %</th>
                        <th className="num">All-In / Jam %</th>
                      </tr>
                    </thead>
                    <tbody>
                      {filteredBrackets.length === 0 ? (
                        <tr>
                          <td colSpan={7} className="pd-empty">
                            {tr('Недостаточно решений на префлопе для таблицы стеков.', 'No preflop decisions found for stack table.')}
                          </td>
                        </tr>
                      ) : (
                        filteredBrackets.map((row) => (
                          <tr
                            key={`${row.table_state}_${row.position}_${row.bracket}`}
                            onClick={() =>
                              openSampleHands(
                                `${row.table_state.toUpperCase()} ${row.position} (${row.bracket} bb)`,
                                row.sample_hand_uids
                              )
                            }
                            style={{ cursor: row.sample_hand_uids.length > 0 ? 'pointer' : undefined }}
                            title={
                              row.sample_hand_uids.length > 0
                                ? tr('Нажмите, чтобы открыть примеры раздач', 'Click to inspect sample hands')
                                : undefined
                            }
                          >
                            <td>
                              <span className="pd-badge" style={{ marginRight: 6 }}>
                                {row.table_state === '5-6max'
                                  ? '5-6max'
                                  : row.table_state === '4max'
                                    ? '4-max'
                                    : row.table_state === '3max'
                                      ? '3-max'
                                      : 'HU'}
                              </span>
                              <b>{row.position}</b>
                            </td>
                            <td>{row.bracket} bb</td>
                            <td className="num">{fmtInt(row.opps, lang)}</td>
                            <td className="num">{fmtPct(row.fold_pct, 1)}</td>
                            <td className="num">{fmtPct(row.limp_pct, 1)}</td>
                            <td className="num">{fmtPct(row.min_raise_pct, 1)}</td>
                            <td className="num" style={{ color: 'var(--a-allin)', fontWeight: 650 }}>
                              {fmtPct(row.jam_pct, 1)}
                            </td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
              ) : null}

              {/* Tournaments List */}
              {subView === 'games' ? (() => {
                const gq = gameSearch.trim().toLowerCase();
                const visibleGames = gq
                  ? data.games.filter((g) => {
                      const multStr =
                        g.multiplier_x100 != null
                          ? `${(g.multiplier_x100 / 100).toFixed(g.multiplier_x100 % 100 === 0 ? 0 : 1)}x`
                          : '';
                      const buyinStr = g.buyin_cents > 0 ? fmtPrizeCell(g.buyin_cents, g.currency_symbol) : '';
                      return `#${g.tournament_id} ${roomLabel(g.room)} ${g.room} ${multStr} ${buyinStr}`
                        .toLowerCase()
                        .includes(gq);
                    })
                  : data.games;
                return (
                <div className="pots-table-wrap">
                  <table className="pd-table pots-table">
                    <thead>
                      <tr>
                        <th>{tr('Время / Турнир', 'Time / Tournament')}</th>
                        <th>{tr('Рум', 'Room')}</th>
                        <th className="num">{tr('Бай-ин', 'Buy-in')}</th>
                        <th className="num">{tr('Множ.', 'Mult')}</th>
                        <th className="num">{tr('Место', 'Place')}</th>
                        <th className="num">{tr('Приз', 'Prize')}</th>
                        <th className="num">{data.is_pool_mode ? tr('Игрок-рук', 'Player-hands') : tr('Раздач', 'Hands')}</th>
                        <th className="num">{tr('Фишки', 'Net')}</th>
                        <th className="num">cEV</th>
                      </tr>
                    </thead>
                    <tbody>
                      {visibleGames.length === 0 ? (
                        <tr>
                          <td colSpan={9} className="pd-empty">
                            {gq
                              ? tr('Турниры по фильтру не найдены.', 'No tournaments match filter.')
                              : data.is_pool_mode
                                ? tr('Выберите Hero или игрока, чтобы увидеть список сыгранных турниров и раздач.', 'Select Hero or a player to browse reconstructed Spin tournaments.')
                                : tr('Нет турниров для отображения.', 'No tournaments to show.')}
                          </td>
                        </tr>
                      ) : (
                        visibleGames.map((g) => (
                          <tr
                            key={`${g.room}_${g.tournament_hash}_${g.first_timestamp_utc}`}
                            onClick={() => handleOpenGame(g)}
                            style={{ cursor: g.sample_hand_uids.length > 0 ? 'pointer' : undefined }}
                            title={
                              g.sample_hand_uids.length > 0
                                ? tr('Нажмите, чтобы открыть раздачи турнира', 'Click to inspect tournament hands')
                                : undefined
                            }
                          >
                            <td>
                              <div style={{ display: 'grid', gap: 1 }}>
                                <span style={{ fontWeight: 600 }}>#{g.tournament_id}</span>
                                <small className="dim" style={{ fontSize: 11 }}>
                                  {g.first_timestamp_utc > 0 ? fmtDateCompact(g.first_timestamp_utc) : '--'}
                                </small>
                              </div>
                            </td>
                            <td>{roomLabel(g.room)}</td>
                            <td className="num">
                              {g.buyin_cents > 0 ? fmtPrizeCell(g.buyin_cents, g.currency_symbol) : '--'}
                            </td>
                            <td className="num">
                              {g.multiplier_x100 != null ? `${(g.multiplier_x100 / 100).toFixed(g.multiplier_x100 % 100 === 0 ? 0 : 1)}x` : '--'}
                            </td>
                            <td className="num">
                              {g.hero_place != null ? (
                                <span className={g.hero_place === 1 ? 'pd-badge gold' : 'pd-badge'}>
                                  {g.hero_place}
                                </span>
                              ) : (
                                '--'
                              )}
                            </td>
                            <td className="num">
                              {g.hero_prize_cents != null
                                ? fmtPrizeCell(g.hero_prize_cents, g.currency_symbol)
                                : '--'}
                            </td>
                            <td className="num">{fmtInt(g.hands, lang)}</td>
                            <td
                              className="num"
                              style={{ color: g.net_chips >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                            >
                              {fmtChipsSigned(g.net_chips, 0)}
                            </td>
                            <td
                              className="num"
                              style={{
                                color: g.ev_chips >= 0 ? 'var(--accent)' : 'var(--a-allin)',
                                fontWeight: 700,
                              }}
                            >
                              {fmtChipsSigned(g.ev_chips, 1)}
                            </td>
                          </tr>
                        ))
                      )}
                    </tbody>
                  </table>
                </div>
                );
              })() : null}
            </section>
          </>
        ) : null}
      </div>

      <Modal
        open={saveModalOpen}
        onClose={() => !saving && setSaveModalOpen(false)}
        title={tr('Сохранить отчёт по Спинам', 'Save Spin Report')}
      >
        <form onSubmit={(e) => void handleConfirmSave(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Название', 'Title')}</span>
            <input
              className="pd-input"
              data-testid="spin-save-title-input"
              required
              autoFocus
              value={saveTitle}
              onChange={(e) => setSaveTitle(e.target.value)}
            />
          </label>
          <label className="pots-field-col">
            <span>{tr('Папка (через /)', 'Folder (use / for nested)')}</span>
            <input
              className="pd-input"
              list="spin-run-folders"
              value={saveFolder}
              onChange={(e) => setSaveFolder(e.target.value)}
              placeholder={tr('Корень (без папки)', 'Root (no folder)')}
            />
            <datalist id="spin-run-folders">
              {runFolders.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={saving} onClick={() => setSaveModalOpen(false)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="submit"
              className="pd-btn gold"
              data-testid="spin-save-confirm"
              disabled={saving || !saveTitle.trim()}
            >
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>
    </div>
  );
};
