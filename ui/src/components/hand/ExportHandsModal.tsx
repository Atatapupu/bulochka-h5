import React, { useEffect, useMemo, useRef, useState } from 'react';
import { CheckCircle2, Download, FolderOpen, X } from 'lucide-react';
import { api } from '../../api/client';
import type {
  ExportHandsFilterRequest,
  ExportHandsPreviewResponse,
  ExportJobStatusDto,
  ExportModalPreset,
  ExportOutputMode,
  ExportTextFormat,
  FilterSpec,
  GameFormat,
  GameType,
  Room,
  SubjectSpec,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../../config/edition';
import {
  BUYIN_QUICK_PRESETS,
  FORMAT_OPTIONS,
  ROOM_OPTIONS,
  cleanPath,
  fileBasename,
  fmtBytes,
  fmtInt,
  formatLabel,
  isCashFormatKey,
  parseBuyinUsdRange,
} from '../../utils/format';
import {
  type DateRangeSpec,
  EMPTY_DATE_RANGE,
  resolveDateRangeTimestamps,
} from '../../utils/uiPrefs';
import { DateRangeControl } from '../DateRangeControl';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';

interface ExportHandsModalProps {
  open: boolean;
  onClose: () => void;
  preset: ExportModalPreset | null;
  subject: SubjectSpec;
  subjectLabel: string;
  initialDateRange: DateRangeSpec;
  initialRoomFilter: Room | '';
  initialGameFilter: GameType;
  initialFormatFilter: GameFormat | 'all_mtt' | '';
  initialBuyinMinUsd: string;
  initialBuyinMaxUsd: string;
  initialOnlyUnknownBuyin: boolean;
  initialExtraFilter?: Pick<
    FilterSpec,
    | 'min_table_max'
    | 'max_table_max'
    | 'min_players'
    | 'max_players'
    | 'battle_royale_stages'
    | 'min_stage_x'
    | 'max_stage_x'
    | 'mystery_bounty_phase'
  > | null;
  mttFamilyFormats: GameFormat[];
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

const VYCHITKA_ZONES_DB = [
  { id: '', ru: 'Все руки', en: 'All hands' },
  { id: '20', ru: 'Ошибки <20%', en: 'Mistakes <20%' },
  { id: '10', ru: '<10%', en: '<10%' },
  { id: '10-20', ru: '10–20%', en: '10–20%' },
] as const;

const VYCHITKA_ZONES_CAB = [
  { id: '20', ru: 'Все ошибки (<20%)', en: 'All mistakes (<20%)' },
  { id: '10', ru: '<10%', en: '<10%' },
  { id: '10-20', ru: '10–20%', en: '10–20%' },
] as const;

function sanitizeFileStem(raw: string): string {
  const cleaned = raw
    .replace(/[\\/:*?"<>|]+/g, '_')
    .replace(/\s+/g, '_')
    .replace(/_+/g, '_')
    .replace(/^_+|_+$/g, '')
    .slice(0, 48);
  return cleaned || 'bulochka_hands';
}

function mapUiZoneToParam(zone: 'all' | '<10%' | '10-20%'): string {
  if (zone === '<10%') return '10';
  if (zone === '10-20%') return '10-20';
  return '20';
}

export const ExportHandsModal: React.FC<ExportHandsModalProps> = ({
  open,
  onClose,
  preset,
  subject,
  subjectLabel,
  initialDateRange,
  initialRoomFilter,
  initialGameFilter,
  initialFormatFilter,
  initialBuyinMinUsd,
  initialBuyinMaxUsd,
  initialOnlyUnknownBuyin,
  initialExtraFilter = null,
  mttFamilyFormats,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const trRef = useRef(tr);
  trRef.current = tr;

  // Editable export filters (reset cleanly whenever modal opens for a preset)
  const [dateRange, setDateRange] = useState<DateRangeSpec>(EMPTY_DATE_RANGE);
  const [roomFilter, setRoomFilter] = useState<Room | ''>('');
  const [formatFilter, setFormatFilter] = useState<GameFormat | 'all_mtt' | ''>('');
  const [buyinMinUsd, setBuyinMinUsd] = useState('');
  const [buyinMaxUsd, setBuyinMaxUsd] = useState('');
  const [onlyUnknownBuyin, setOnlyUnknownBuyin] = useState(false);
  const [vychitkaZone, setVychitkaZone] = useState('');
  const [onlyWithHoleCards, setOnlyWithHoleCards] = useState(false);

  // Format & packaging options
  const [textFormat, setTextFormat] = useState<ExportTextFormat>('original');
  const [outputMode, setOutputMode] = useState<ExportOutputMode>('single_txt');
  const [anonymize, setAnonymize] = useState(false);

  // Spot resolution state
  const [spotUids, setSpotUids] = useState<number[] | null>(null);
  const [spotResolving, setSpotResolving] = useState(false);

  // Preview + Job state
  const [preview, setPreview] = useState<ExportHandsPreviewResponse | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [previewNonce, setPreviewNonce] = useState(0);
  const [job, setJob] = useState<ExportJobStatusDto | null>(null);
  const [starting, setStarting] = useState(false);
  const [browserDownloading, setBrowserDownloading] = useState(false);
  const [browserDoneCount, setBrowserDoneCount] = useState<number | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const pollTimerRef = useRef<number | null>(null);
  const downloadAbortRef = useRef<AbortController | null>(null);

  const stopPolling = () => {
    if (pollTimerRef.current != null) {
      window.clearTimeout(pollTimerRef.current);
      pollTimerRef.current = null;
    }
    if (downloadAbortRef.current != null) {
      downloadAbortRef.current.abort();
      downloadAbortRef.current = null;
    }
  };

  useEffect(() => () => stopPolling(), []);

  // Initialize controls each time the modal opens
  useEffect(() => {
    if (!open || !preset) return;
    stopPolling();
    setJob(null);
    setActionError(null);
    setPreviewError(null);
    setStarting(false);
    setBrowserDownloading(false);
    setBrowserDoneCount(null);

    if (preset.mode === 'vychitka') {
      setDateRange(EMPTY_DATE_RANGE);
      setRoomFilter('');
      setFormatFilter('');
      setBuyinMinUsd('');
      setBuyinMaxUsd('');
      setOnlyUnknownBuyin(false);
      setVychitkaZone(mapUiZoneToParam(preset.zone));
      setOnlyWithHoleCards(false);
      setSpotUids(null);
      setSpotResolving(false);
    } else if (preset.mode === 'pot_report') {
      setDateRange(EMPTY_DATE_RANGE);
      setRoomFilter('');
      setFormatFilter('');
      setBuyinMinUsd('');
      setBuyinMaxUsd('');
      setOnlyUnknownBuyin(false);
      setVychitkaZone('');
      setOnlyWithHoleCards(false);
      setSpotUids(null);
      setSpotResolving(false);
    } else if (preset.mode === 'spot') {
      setDateRange(EMPTY_DATE_RANGE);
      setRoomFilter('');
      setFormatFilter('');
      setBuyinMinUsd('');
      setBuyinMaxUsd('');
      setOnlyUnknownBuyin(false);
      setVychitkaZone('');
      setOnlyWithHoleCards(false);
      if (preset.handUids) {
        setSpotUids(preset.handUids);
        setSpotResolving(false);
      } else if (preset.fetchHandUids) {
        let cancelled = false;
        setSpotUids(null);
        setSpotResolving(true);
        preset
          .fetchHandUids()
          .then((uids) => {
            if (!cancelled) {
              setSpotUids(uids);
              setSpotResolving(false);
            }
          })
          .catch((err: unknown) => {
            if (!cancelled) {
              setSpotResolving(false);
              setPreviewError(
                err instanceof Error
                  ? err.message
                  : trRef.current('Не удалось собрать список раздач спота', 'Failed to resolve spot hands')
              );
            }
          });
        return () => {
          cancelled = true;
        };
      } else {
        setSpotUids([]);
        setSpotResolving(false);
      }
    } else {
      setDateRange(initialDateRange);
      setRoomFilter(initialRoomFilter);
      setFormatFilter(initialFormatFilter);
      setBuyinMinUsd(initialBuyinMinUsd);
      setBuyinMaxUsd(initialBuyinMaxUsd);
      setOnlyUnknownBuyin(initialOnlyUnknownBuyin);
      setVychitkaZone('');
      setOnlyWithHoleCards(false);
      setSpotUids(null);
      setSpotResolving(false);
    }
    return undefined;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, preset]);

  const isCabinetVychitka = preset?.mode === 'vychitka' && preset.scope === 'cabinet';
  const isCashScope = isCashFormatKey(formatFilter);

  const previewPayload: ExportHandsFilterRequest | null = useMemo(() => {
    if (!open || !preset) return null;
    if (preset.mode === 'pot_report') {
      return {
        source_mode: 'pot_report',
        subject,
        pot_report_req: preset.potReportReq,
        pot_drill: preset.potDrill ?? null,
        expected_db_uuid: preset.expectedDbUuid ?? undefined,
      };
    }
    if (preset.mode === 'spot') {
      if (spotUids == null) return null;
      return {
        source_mode: 'hand_uids',
        subject,
        hand_uids: spotUids,
      };
    }

    const filter: FilterSpec = {};
    if (!isCabinetVychitka) {
      filter.game_types = [initialGameFilter];
    }
    if (roomFilter) {
      filter.rooms = [roomFilter];
    }
    if (!isCabinetVychitka) {
      if (formatFilter === 'all_mtt') {
        const list =
          mttFamilyFormats.length > 0 ? mttFamilyFormats : (['mtt', 'pko', 'mystery_bounty'] as GameFormat[]);
        filter.game_formats = list;
      } else if (formatFilter) {
        filter.game_formats = [formatFilter];
      }
      if (!isCashScope) {
        if (onlyUnknownBuyin) {
          filter.only_unknown_buyin = true;
        } else {
          const { minCents, maxCents } = parseBuyinUsdRange(buyinMinUsd, buyinMaxUsd);
          if (minCents != null) filter.min_buyin_cents = minCents;
          if (maxCents != null) filter.max_buyin_cents = maxCents;
        }
      }
      if (onlyWithHoleCards) {
        filter.only_with_hole_cards = true;
      }
      if (initialExtraFilter) {
        if (initialExtraFilter.min_table_max != null) {
          filter.min_table_max = initialExtraFilter.min_table_max;
        }
        if (initialExtraFilter.max_table_max != null) {
          filter.max_table_max = initialExtraFilter.max_table_max;
        }
        if (initialExtraFilter.min_players != null) {
          filter.min_players = initialExtraFilter.min_players;
        }
        if (initialExtraFilter.max_players != null) {
          filter.max_players = initialExtraFilter.max_players;
        }
        if (
          initialExtraFilter.battle_royale_stages &&
          initialExtraFilter.battle_royale_stages.length > 0 &&
          (!formatFilter || formatFilter === 'battle_royale')
        ) {
          filter.battle_royale_stages = initialExtraFilter.battle_royale_stages;
        }
        if (!isCashScope) {
          if (initialExtraFilter.min_stage_x != null && initialExtraFilter.min_stage_x >= 0) {
            filter.min_stage_x = initialExtraFilter.min_stage_x;
          }
          if (initialExtraFilter.max_stage_x != null && initialExtraFilter.max_stage_x >= 0) {
            filter.max_stage_x = initialExtraFilter.max_stage_x;
          }
        }
        if (
          initialExtraFilter.mystery_bounty_phase &&
          (!formatFilter || formatFilter === 'mystery_bounty')
        ) {
          filter.mystery_bounty_phase = initialExtraFilter.mystery_bounty_phase;
        }
      }
    }
    const { minTs, maxTs } = resolveDateRangeTimestamps(dateRange);
    if (minTs != null) filter.min_timestamp_utc = minTs;
    if (maxTs != null) filter.max_timestamp_utc = maxTs;

    if (preset.mode === 'vychitka') {
      return {
        source_mode: preset.scope === 'cabinet' ? 'cabinet' : 'db',
        subject: preset.scope === 'db' ? subject : undefined,
        filter,
        vychitka_zone: vychitkaZone || '20',
        vychitka_street: preset.street || undefined,
        vychitka_topic: preset.topic || undefined,
        vychitka_hero_nick: preset.heroNick || undefined,
        vychitka_only_unreviewed: preset.onlyUnreviewed,
        vychitka_only_starred: preset.onlyStarred,
        vychitka_player: preset.playerParam || undefined,
      };
    }

    return {
      source_mode: 'db',
      subject,
      filter,
      vychitka_zone: vychitkaZone || undefined,
    };
  }, [
    open,
    preset,
    spotUids,
    subject,
    isCabinetVychitka,
    initialGameFilter,
    roomFilter,
    formatFilter,
    mttFamilyFormats,
    isCashScope,
    onlyUnknownBuyin,
    buyinMinUsd,
    buyinMaxUsd,
    onlyWithHoleCards,
    dateRange,
    vychitkaZone,
    initialExtraFilter,
  ]);

  const exportPayload: ExportHandsFilterRequest | null = useMemo(() => {
    if (!previewPayload) return null;
    return {
      ...previewPayload,
      format: anonymize ? 'pokerstars' : textFormat,
      output_mode: outputMode,
      chunk_size: 10_000,
      anonymize,
    };
  }, [previewPayload, anonymize, textFormat, outputMode]);

  // Memoize preview key so toggling .txt/.zip/anonymize or parent re-renders NEVER rescans the DB.
  const previewKey = useMemo(
    () => (previewPayload ? JSON.stringify(previewPayload) : ''),
    [previewPayload]
  );

  // Debounced live count preview
  useEffect(() => {
    if (!open || !previewKey) {
      setPreview(null);
      return;
    }
    const payload = JSON.parse(previewKey) as ExportHandsFilterRequest;
    const ac = new AbortController();
    const t = window.setTimeout(() => {
      setPreviewLoading(true);
      setPreviewError(null);
      api
        .previewHandsExport(payload, ac.signal)
        .then((res) => {
          if (!ac.signal.aborted) {
            setPreview(res);
          }
        })
        .catch((err: unknown) => {
          if (ac.signal.aborted) return;
          setPreview(null);
          setPreviewError(
            err instanceof Error ? err.message : trRef.current('Ошибка подсчёта', 'Preview error')
          );
        })
        .finally(() => {
          if (!ac.signal.aborted) setPreviewLoading(false);
        });
    }, preset?.mode === 'spot' || preset?.mode === 'pot_report' ? 30 : 180);

    return () => {
      ac.abort();
      window.clearTimeout(t);
    };
  }, [open, previewKey, previewNonce, preset?.mode]);

  const contextBadge = useMemo(() => {
    if (!preset) return '';
    if (preset.mode === 'spot' || preset.mode === 'pot_report') return preset.label;
    if (preset.mode === 'vychitka') {
      return preset.scope === 'cabinet'
        ? tr('Вычитка · Кабинет', 'Vychitka · Cabinet')
        : tr(`Вычитка · ${subjectLabel}`, `Vychitka · ${subjectLabel}`);
    }
    return subject.kind === 'all' ? tr('Вся база', 'All Players') : subjectLabel;
  }, [preset, subject.kind, subjectLabel, tr]);

  const startPollJob = (jobId: string) => {
    stopPolling();
    const tick = async () => {
      try {
        const snap = await api.getHandsExportJob(jobId);
        setJob(snap);
        if (snap.status === 'running') {
          pollTimerRef.current = window.setTimeout(() => void tick(), 220);
        } else if (snap.status === 'done') {
          onNotify?.(
            'good',
            trRef.current(
              `Экспорт готов: ${fmtInt(snap.exported)} раздач`,
              `Export ready: ${fmtInt(snap.exported, 'en')} hands`
            )
          );
        } else if (snap.status === 'error' && snap.error) {
          setActionError(snap.error);
        }
      } catch (err: unknown) {
        setActionError(
          err instanceof Error ? err.message : trRef.current('Ошибка статуса экспорта', 'Export status failed')
        );
      }
    };
    pollTimerRef.current = window.setTimeout(() => void tick(), 180);
  };

  const handleExport = async () => {
    if (!exportPayload || starting || job?.status === 'running' || browserDownloading || previewLoading || spotResolving || !preview || preview.matched === 0) return;
    setStarting(true);
    setActionError(null);
    setBrowserDoneCount(null);
    setJob(null);

    const requestWithSnapshot: ExportHandsFilterRequest = {
      ...exportPayload,
      expected_db_uuid: preview.db_uuid ?? undefined,
      expected_db_snapshot_sig: preview.db_snapshot_sig ?? undefined,
    };

    const isZip = outputMode !== 'single_txt';
    const ext = isZip ? 'zip' : 'txt';
    const dayTag = new Date().toISOString().slice(0, 10);
    const defaultName = `${sanitizeFileStem(contextBadge)}_${dayTag}.${ext}`;

    try {
      const saveRes = await api.saveFile({
        title: tr('Сохранить экспорт раздач', 'Save exported hands'),
        default_name: defaultName,
        filters: [
          isZip
            ? { name: 'ZIP архив (*.zip)', extensions: ['zip'] }
            : { name: 'Poker Hand History (*.txt)', extensions: ['txt'] },
        ],
      });
      if (saveRes.cancelled) return;

      if (saveRes.path) {
        const started = await api.startHandsExport({
          ...requestWithSnapshot,
          output_path: saveRes.path,
        });
        setJob(started);
        if (started.status === 'running') {
          startPollJob(started.job_id);
        }
        return;
      }

      // Browser session fallback (no native Windows window host)
      const ac = new AbortController();
      downloadAbortRef.current = ac;
      setBrowserDownloading(true);
      try {
        const { blob, filename } = await api.downloadHandsExport(requestWithSnapshot, ac.signal);
        if (ac.signal.aborted) return;
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = filename || defaultName;
        document.body.appendChild(a);
        a.click();
        a.remove();
        window.setTimeout(() => URL.revokeObjectURL(url), 1000);
        setBrowserDoneCount(preview.matched);
        onNotify?.(
          'good',
          tr(`Скачано раздач: ${fmtInt(preview.matched)}`, `Downloaded ${fmtInt(preview.matched, 'en')} hands`)
        );
      } finally {
        if (downloadAbortRef.current === ac) downloadAbortRef.current = null;
        setBrowserDownloading(false);
      }
    } catch (err: unknown) {
      if ((err as { name?: string } | null)?.name === 'AbortError') return;
      const msg = err instanceof Error ? err.message : tr('Ошибка экспорта', 'Export failed');
      setActionError(msg);
      if ((err as { status?: number } | null)?.status === 409) {
        setPreviewNonce((n) => n + 1);
      }
    } finally {
      setStarting(false);
    }
  };

  const isRunning = starting || job?.status === 'running' || browserDownloading;
  const isScanningPhase =
    job?.status === 'running' && (job.phase === 'scanning' || job.phase === 'preparing');
  const pct =
    job && job.total_matched > 0
      ? Math.min(100, Math.round((job.exported / job.total_matched) * 100))
      : 0;

  const handleClose = () => {
    if (job?.status === 'running') {
      void api.cancelHandsExportJob(job.job_id).catch(() => {});
    }
    stopPolling();
    onClose();
  };

  return (
    <Modal
      open={open}
      onClose={handleClose}
      title={
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <Download size={15} style={{ color: 'var(--accent)' }} />
          <span>{tr('Экспорт раздач', 'Export Hands')}</span>
          {contextBadge ? (
            <span
              className="pd-badge gold"
              title={contextBadge}
              style={{
                fontSize: 11,
                maxWidth: 300,
                overflow: 'hidden',
                textOverflow: 'ellipsis',
                whiteSpace: 'nowrap',
                display: 'inline-block',
              }}
            >
              {contextBadge}
            </span>
          ) : null}
        </span>
      }
      footer={
        <>
          <button type="button" className="pd-btn sm ghost" onClick={handleClose}>
            {tr('Закрыть', 'Close')}
          </button>
          <button
            type="button"
            className="pd-btn sm gold"
            data-testid="export-modal-submit-btn"
            disabled={
              isRunning ||
              spotResolving ||
              previewLoading ||
              !preview ||
              preview.matched === 0
            }
            onClick={() => void handleExport()}
          >
            <Download size={13} />
            {browserDownloading
              ? tr('Скачивание…', 'Downloading…')
              : isRunning
                ? tr('Экспорт…', 'Exporting…')
                : tr('Экспортировать…', 'Export…')}
          </button>
        </>
      }
    >
      <div className="pd-export-form" data-testid="export-hands-modal">
        {/* 1. Filters block */}
        {preset?.mode === 'pot_report' ? (
          <div className="pd-export-summary">
            <span className="dim" style={{ fontSize: 12.5 }}>
              {tr(
                'Выгрузка всех раздач из отчёта «Банки и позиции» (потоково на диск без лимита).',
                'Exporting all hands from Pots & Positions report (streaming to disk, no cap).'
              )}
            </span>
          </div>
        ) : preset?.mode === 'spot' ? (
          <div className="pd-export-summary">
            <span className="dim" style={{ fontSize: 12.5 }}>
              {spotResolving
                ? tr('Собираем раздачи выбранного спота…', 'Collecting hands for this spot…')
                : tr(`Выгрузка выбранного списка (${fmtInt(spotUids?.length ?? 0)} раздач).`, `Exporting selected hand set (${fmtInt(spotUids?.length ?? 0, 'en')} hands).`)}
            </span>
          </div>
        ) : (
          <div style={{ display: 'grid', gap: 10 }}>
            <div className="form-row">
              <DateRangeControl
                compact
                label={tr('Период дат', 'Date range')}
                value={dateRange}
                onChange={setDateRange}
              />
            </div>

            {isCabinetVychitka ? (
              <div className="form-row">
                <label>{tr('Рум', 'Room')}</label>
                <PdSelect
                  fullWidth
                  size="sm"
                  ariaLabel={tr('Фильтр по руму', 'Room filter')}
                  value={roomFilter}
                  options={[
                    { value: '', label: tr('Все румы', 'All rooms') },
                    ...ROOM_OPTIONS.map((r) => ({ value: r.id, label: r.label })),
                  ]}
                  onChange={(val) => setRoomFilter(val as Room | '')}
                />
              </div>
            ) : (
              <div className="pd-filter-grid">
                <div className="form-row">
                  <label>{tr('Рум', 'Room')}</label>
                  <PdSelect
                    fullWidth
                    size="sm"
                    ariaLabel={tr('Фильтр по руму', 'Room filter')}
                    value={roomFilter}
                    options={[
                      { value: '', label: tr('Все румы', 'All rooms') },
                      ...ROOM_OPTIONS.map((r) => ({ value: r.id, label: r.label })),
                    ]}
                    onChange={(val) => setRoomFilter(val as Room | '')}
                  />
                </div>
                <div className="form-row">
                  <label>{tr('Формат', 'Format')}</label>
                  <PdSelect
                    fullWidth
                    size="sm"
                    ariaLabel={tr('Фильтр по формату', 'Format filter')}
                    value={formatFilter}
                    options={[
                      { value: '', label: tr('Все форматы', 'All formats') },
                      { value: 'all_mtt', label: tr('MTT (все)', 'MTT (all)') },
                      ...FORMAT_OPTIONS.map((f) => ({ value: f.id, label: formatLabel(f.id, lang) })),
                    ]}
                    onChange={(val) => setFormatFilter(val as GameFormat | 'all_mtt' | '')}
                  />
                </div>
              </div>
            )}

            {!isCabinetVychitka && !isCashScope ? (
              <div className="form-row">
                <label>{tr('Бай-ин (USD)', 'Buy-in (USD)')}</label>
                <div
                  style={{
                    display: 'grid',
                    gridTemplateColumns: 'minmax(0, 1fr) auto minmax(0, 1fr)',
                    alignItems: 'center',
                    gap: 8,
                  }}
                >
                  <input
                    type="number"
                    min={0}
                    step="any"
                    className="pd-input sm"
                    data-testid="export-buyin-min"
                    placeholder={tr('от, $', 'min $')}
                    value={buyinMinUsd}
                    onChange={(e) => {
                      setBuyinMinUsd(e.target.value);
                      setOnlyUnknownBuyin(false);
                    }}
                    style={{ width: '100%', minWidth: 0, boxSizing: 'border-box' }}
                  />
                  <span style={{ color: 'var(--text-muted)' }}>–</span>
                  <input
                    type="number"
                    min={0}
                    step="any"
                    className="pd-input sm"
                    data-testid="export-buyin-max"
                    placeholder={tr('до, $', 'max $')}
                    value={buyinMaxUsd}
                    onChange={(e) => {
                      setBuyinMaxUsd(e.target.value);
                      setOnlyUnknownBuyin(false);
                    }}
                    style={{ width: '100%', minWidth: 0, boxSizing: 'border-box' }}
                  />
                </div>
                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 4 }}>
                  {BUYIN_QUICK_PRESETS.map((p) => {
                    const isActive = p.unknown
                      ? onlyUnknownBuyin
                      : !onlyUnknownBuyin && buyinMinUsd === p.minUsd && buyinMaxUsd === p.maxUsd;
                    return (
                      <button
                        key={p.key}
                        type="button"
                        className={`pd-btn xs ${isActive ? 'active' : ''}`}
                        aria-pressed={isActive}
                        onClick={() => {
                          if (isActive) {
                            setBuyinMinUsd('');
                            setBuyinMaxUsd('');
                            setOnlyUnknownBuyin(false);
                          } else {
                            setBuyinMinUsd(p.minUsd);
                            setBuyinMaxUsd(p.maxUsd);
                            setOnlyUnknownBuyin(p.unknown);
                          }
                        }}
                      >
                        {tr(p.ru, p.en)}
                      </button>
                    );
                  })}
                </div>
              </div>
            ) : null}

            {!IS_OFFLINE_BUILD && !isOfflineEdition() ? (
            <div className="form-row">
              <label>{tr('Зона Вычитки', 'Vychitka zone')}</label>
              <div className="pd-seg" role="group" aria-label={tr('Зона Вычитки', 'Vychitka zone')}>
                {(preset?.mode === 'vychitka' ? VYCHITKA_ZONES_CAB : VYCHITKA_ZONES_DB).map((z) => (
                  <button
                    key={z.id || 'all'}
                    type="button"
                    data-testid={`export-zone-${z.id || 'all'}`}
                    aria-pressed={vychitkaZone === z.id}
                    onClick={() => setVychitkaZone(z.id)}
                  >
                    {tr(z.ru, z.en)}
                  </button>
                ))}
              </div>
              {preset?.mode === 'vychitka' && (preset.street || preset.topic || preset.heroNick || preset.onlyUnreviewed || preset.onlyStarred) ? (
                <div className="faint" style={{ fontSize: 11, marginTop: 2 }}>
                  {[
                    preset.street ? `${tr('Улица', 'Street')}: ${preset.street}` : null,
                    preset.topic ? `${tr('Тема', 'Topic')}: ${preset.topic}` : null,
                    preset.heroNick ? `${tr('Ник', 'Nick')}: ${preset.heroNick}` : null,
                    preset.onlyUnreviewed ? tr('Только неразобранные', 'Unreviewed only') : null,
                    preset.onlyStarred ? tr('Только ★', 'Starred only') : null,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                </div>
              ) : null}
            </div>
            ) : null}

            {!isCabinetVychitka ? (
              <label style={{ display: 'inline-flex', alignItems: 'center', gap: 7, fontSize: 12.5, cursor: 'pointer' }}>
                <input
                  type="checkbox"
                  checked={onlyWithHoleCards}
                  onChange={(e) => setOnlyWithHoleCards(e.target.checked)}
                />
                <span>{tr('Только с известными картами', 'Only hands with known hole cards')}</span>
              </label>
            ) : null}
          </div>
        )}

        {/* 2. Format & Output */}
        <div style={{ display: 'grid', gap: 9, borderTop: '1px solid var(--line)', paddingTop: 10 }}>
          <div className="pd-filter-grid">
            <div className="form-row">
              <label>{tr('Формат текста', 'Text format')}</label>
              <div className="pd-seg" role="group" aria-label={tr('Формат текста', 'Text format')}>
                <button
                  type="button"
                  disabled={anonymize}
                  aria-pressed={!anonymize && textFormat === 'original'}
                  onClick={() => setTextFormat('original')}
                >
                  {tr('Оригинал', 'Original')}
                </button>
                <button
                  type="button"
                  aria-pressed={anonymize || textFormat === 'pokerstars'}
                  onClick={() => setTextFormat('pokerstars')}
                >
                  PokerStars HH
                </button>
              </div>
            </div>

            <div className="form-row">
              <label>{tr('Упаковка файла', 'Output mode')}</label>
              <div className="pd-seg" role="group" aria-label={tr('Упаковка файла', 'Output mode')}>
                <button
                  type="button"
                  data-testid="export-output-single_txt"
                  aria-pressed={outputMode === 'single_txt'}
                  onClick={() => setOutputMode('single_txt')}
                >
                  .txt
                </button>
                <button
                  type="button"
                  data-testid="export-output-zip_by_day"
                  aria-pressed={outputMode === 'zip_by_day'}
                  onClick={() => setOutputMode('zip_by_day')}
                >
                  {tr('.zip дни', '.zip days')}
                </button>
                <button
                  type="button"
                  data-testid="export-output-zip_chunks"
                  aria-pressed={outputMode === 'zip_chunks'}
                  onClick={() => setOutputMode('zip_chunks')}
                >
                  {tr('.zip по 10k', '.zip 10k')}
                </button>
              </div>
            </div>
          </div>

          <label style={{ display: 'inline-flex', alignItems: 'center', gap: 7, fontSize: 12.5, cursor: 'pointer' }}>
            <input
              type="checkbox"
              data-testid="export-anonymize-checkbox"
              checked={anonymize}
              onChange={(e) => setAnonymize(e.target.checked)}
            />
            <span>
              {tr('Скрыть ники (Hero / Villain_1…)', 'Anonymize names (Hero / Villain_1…)')}
            </span>
          </label>
          {anonymize ? (
            <div className="faint" style={{ fontSize: 11, marginTop: -5 }}>
              {tr(
                'При анонимизации выгрузка автоматически конвертируется в чистый формат PokerStars HH.',
                'Anonymized exports are automatically written in clean PokerStars HH format.'
              )}
            </div>
          ) : null}
        </div>

        {/* 3. Live Count / Job Progress / Result */}
        <div className="pd-export-summary">
          <span className="dim" style={{ fontSize: 12.5 }}>
            {tr('Найдено под фильтры:', 'Matched hands:')}
          </span>
          <b
            className="num"
            data-testid="export-preview-count"
            style={{
              fontSize: 14,
              color: preview && preview.matched > 0 ? 'var(--accent)' : 'var(--dim)',
            }}
          >
            {spotResolving || previewLoading
              ? tr('Считаю…', 'Counting…')
              : preview
                ? `${fmtInt(preview.matched, lang)}`
                : '--'}
          </b>
        </div>

        {preview?.recommended_zip && outputMode === 'single_txt' ? (
          <div className="faint" style={{ fontSize: 11.5 }}>
            {tr(
              'Раздач больше 50 000 — удобнее выбрать «.zip дни» или «.zip по 10k», чтобы файл не был слишком тяжёлым.',
              'More than 50,000 hands — “.zip days” or “.zip 10k” is easier to import into solvers and trackers.'
            )}
          </div>
        ) : null}

        {previewError || actionError ? (
          <div className="pd-inline-err" style={{ fontSize: 12 }}>
            {actionError || previewError}
          </div>
        ) : null}

        {job && job.status === 'running' ? (
          <div style={{ display: 'grid', gap: 6 }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', fontSize: 12 }}>
              <span className="num">
                {isScanningPhase
                  ? tr('Подготовка списка раздач…', 'Scanning matching hands…')
                  : `${fmtInt(job.exported, lang)} / ${fmtInt(job.total_matched, lang)} (${pct}%)`}
              </span>
              <span className="faint num">
                {isScanningPhase ? '' : fmtBytes(job.bytes_written, lang)}
              </span>
            </div>
            <div className={isScanningPhase ? 'imp-progress-bar' : 'pd-export-progress-track'}>
              {isScanningPhase ? (
                <div className="imp-progress-fill indeterminate" />
              ) : (
                <div className="pd-export-progress-bar" style={{ width: `${pct}%` }} />
              )}
            </div>
            <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => void api.cancelHandsExportJob(job.job_id)}
              >
                <X size={12} />
                {tr('Отмена', 'Cancel')}
              </button>
            </div>
          </div>
        ) : null}

        {job && job.status === 'done' ? (
          <div
            className="pd-export-summary"
            style={{ borderColor: 'var(--hero)', background: 'rgba(72, 187, 120, 0.08)' }}
          >
            <div style={{ display: 'flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
              <CheckCircle2 size={15} style={{ color: 'var(--hero)', flex: 'none' }} />
              <div style={{ fontSize: 12.5, minWidth: 0 }}>
                <div className="num" style={{ fontWeight: 600 }}>
                  {tr(
                    `Выгружено ${fmtInt(job.exported, lang)} раздач (${fmtBytes(job.bytes_written, lang)})`,
                    `Exported ${fmtInt(job.exported, lang)} hands (${fmtBytes(job.bytes_written, lang)})`
                  )}
                </div>
                <div className="faint" style={{ fontSize: 11, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                  {fileBasename(cleanPath(job.output_path))}
                </div>
              </div>
            </div>
            <button
              type="button"
              className="pd-btn xs"
              onClick={() => void api.revealPath(job.output_path).catch(() => {})}
            >
              <FolderOpen size={12} />
              {tr('Открыть папку', 'Open folder')}
            </button>
          </div>
        ) : null}

        {browserDoneCount != null ? (
          <div
            className="pd-export-summary"
            data-testid="export-browser-done"
            style={{ borderColor: 'var(--hero)', background: 'rgba(72, 187, 120, 0.08)' }}
          >
            <div style={{ display: 'flex', alignItems: 'center', gap: 7 }}>
              <CheckCircle2 size={15} style={{ color: 'var(--hero)' }} />
              <span style={{ fontSize: 12.5 }} className="num">
                {tr(
                  `Файл скачан (${fmtInt(browserDoneCount, lang)} раздач)`,
                  `File downloaded (${fmtInt(browserDoneCount, lang)} hands)`
                )}
              </span>
            </div>
          </div>
        ) : null}
      </div>
    </Modal>
  );
};
