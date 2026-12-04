import React, { useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, BookOpen, Compass, Layers, Sparkles, Target } from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaStatusDto,
  FilterSpec,
  StartStudySetResponse,
  StudySetMode,
  StudySetPreviewResponse,
  SubjectSpec,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { fmtInt } from '../../utils/format';
import { Modal } from '../Modal';

export interface SpotAnalysisModalProps {
  open: boolean;
  onClose: () => void;
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  spotTitle: string;
  focusStreet?: string;
  statId?: string;
  initialHandUids: number[];
  totalAvailableHands?: number | null;
  fetchKnownHandUids?: (limit: number, signal?: AbortSignal) => Promise<number[]>;
  bulochkaStatus?: BulochkaStatusDto | null;
  onStarted: (res: StartStudySetResponse, mode: StudySetMode) => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

const SAMPLE_PRESETS = [25, 50, 100, 200] as const;

const STREET_CHOICES = [
  { id: '', ru: 'Авто / Все', en: 'Auto / All' },
  { id: 'preflop', ru: 'Префлоп', en: 'Preflop' },
  { id: 'flop', ru: 'Флоп', en: 'Flop' },
  { id: 'turn', ru: 'Тёрн', en: 'Turn' },
  { id: 'river', ru: 'Ривер', en: 'River' },
] as const;

function inferInitialStreet(rawStreet?: string, spotTitle?: string, statId?: string): string {
  const norm = (rawStreet || '').trim().toLowerCase();
  if (norm === 'preflop' || norm === 'flop' || norm === 'turn' || norm === 'river') return norm;
  const hay = `${statId || ''} ${spotTitle || ''}`.toLowerCase();
  if (/\b(river|ривер|riv)\b/.test(hay)) return 'river';
  if (/\b(turn|тёрн|терн|trn)\b/.test(hay)) return 'turn';
  if (/\b(flop|флоп|flp)\b/.test(hay)) return 'flop';
  if (/\b(preflop|префлоп|rfi|vpip|pfr|3bet|threebet|4bet|steal|squeeze|limp|iso)\b/.test(hay)) {
    return 'preflop';
  }
  return '';
}

function fmtEta(seconds: number, ru: boolean): string {
  if (seconds <= 0) return ru ? 'мгновенно (из кэша)' : 'instant (cached)';
  if (seconds < 60) return ru ? `~${seconds} сек` : `~${seconds}s`;
  const m = Math.floor(seconds / 60);
  const s = seconds % 60;
  return ru ? `~${m} мин ${s} сек` : `~${m}m ${s}s`;
}

export const SpotAnalysisModal: React.FC<SpotAnalysisModalProps> = ({
  open,
  onClose,
  subject,
  subjectLabel,
  filter,
  spotTitle,
  focusStreet: rawFocusStreet,
  statId,
  initialHandUids,
  totalAvailableHands = null,
  fetchKnownHandUids,
  bulochkaStatus = null,
  onStarted,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const isRu = lang === 'ru';

  const defaultLimit = useMemo(() => {
    const base = initialHandUids.length;
    if (base > 100) return 200;
    if (base > 50) return 100;
    if (base > 25 || totalAvailableHands == null || totalAvailableHands >= 50) return 50;
    return 25;
  }, [initialHandUids.length, totalAvailableHands]);

  const [sampleSize, setSampleSize] = useState<number>(defaultLimit);
  const [setName, setSetName] = useState<string>('');
  const [focusStreet, setFocusStreet] = useState<string>('');
  const [mode, setMode] = useState<StudySetMode>('study_all');
  const [modeTouched, setModeTouched] = useState<boolean>(false);
  const [coachPlayer, setCoachPlayer] = useState<string>('');
  const [includeAlreadySent, setIncludeAlreadySent] = useState<boolean>(false);

  const [handUids, setHandUids] = useState<number[]>(initialHandUids);
  const [loadingHands, setLoadingHands] = useState<boolean>(false);
  const [preview, setPreview] = useState<StudySetPreviewResponse | null>(null);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);
  const [previewErr, setPreviewErr] = useState<string | null>(null);
  const [starting, setStarting] = useState<boolean>(false);

  const handsAbortRef = useRef<AbortController | null>(null);
  const previewAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    if (!open) {
      handsAbortRef.current?.abort();
      previewAbortRef.current?.abort();
      return;
    }
    const street = inferInitialStreet(rawFocusStreet, spotTitle, statId);
    const hasSubjectInTitle =
      subjectLabel && spotTitle.toLowerCase().includes(subjectLabel.toLowerCase());
    const cleanTitle = spotTitle.trim() || tr('Разбор спота', 'Spot Analysis');
    setSetName(hasSubjectInTitle || !subjectLabel ? cleanTitle : `${cleanTitle} · ${subjectLabel}`);
    setFocusStreet(street);
    setSampleSize(defaultLimit);
    setModeTouched(false);
    setCoachPlayer('');
    setIncludeAlreadySent(false);
    setPreview(null);
    setPreviewErr(null);
    setHandUids(initialHandUids);
  }, [open, rawFocusStreet, spotTitle, statId, subjectLabel, defaultLimit, initialHandUids, tr]);

  useEffect(() => {
    if (!open) return;
    if (!fetchKnownHandUids) {
      setHandUids(initialHandUids.slice(0, sampleSize));
      return;
    }
    handsAbortRef.current?.abort();
    const ac = new AbortController();
    handsAbortRef.current = ac;
    setLoadingHands(true);
    fetchKnownHandUids(sampleSize, ac.signal)
      .then((uids) => {
        if (ac.signal.aborted) return;
        setHandUids(uids.slice(0, sampleSize));
      })
      .catch(() => {
        if (!ac.signal.aborted) {
          setHandUids(initialHandUids.slice(0, sampleSize));
        }
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoadingHands(false);
      });
    return () => ac.abort();
  }, [open, sampleSize, fetchKnownHandUids, initialHandUids]);

  useEffect(() => {
    if (!open) return;
    previewAbortRef.current?.abort();
    const ac = new AbortController();
    previewAbortRef.current = ac;
    setPreviewLoading(true);
    setPreviewErr(null);
    api
      .bulochkaStudyPreview(
        {
          subject,
          filter,
          hand_uids: handUids,
          focus_street: focusStreet || null,
          stat_id: statId || null,
          coach_player_name: coachPlayer.trim() || null,
          include_already_sent: includeAlreadySent,
        },
        ac.signal
      )
      .then((res) => {
        if (ac.signal.aborted) return;
        setPreview(res);
        if (!modeTouched) {
          setMode(res.recommended_mode);
        }
      })
      .catch((err: unknown) => {
        if (ac.signal.aborted) return;
        setPreviewErr(
          err instanceof Error ? err.message : tr('Не удалось рассчитать спот', 'Preview failed')
        );
      })
      .finally(() => {
        if (!ac.signal.aborted) setPreviewLoading(false);
      });
    return () => ac.abort();
  }, [
    open,
    subject,
    filter,
    handUids,
    focusStreet,
    statId,
    coachPlayer,
    includeAlreadySent,
    modeTouched,
    tr,
  ]);

  const connected = bulochkaStatus?.connected ?? true;
  const canStart =
    open &&
    connected &&
    !loadingHands &&
    !previewLoading &&
    !starting &&
    preview != null &&
    (mode === 'study_all' ? preview.eligible_hands > 0 : preview.mistakes_will_send > 0);

  const handleStart = async () => {
    if (!preview || starting) return;
    setStarting(true);
    try {
      const res = await api.bulochkaStudyStart({
        name: setName.trim() || null,
        mode,
        subject,
        filter,
        hand_uids: handUids,
        focus_street: focusStreet || null,
        stat_id: statId || null,
        coach_player_name: mode === 'mistakes' && coachPlayer.trim() ? coachPlayer.trim() : null,
        include_already_sent: mode === 'mistakes' ? includeAlreadySent : true,
        max_hands: mode === 'study_all' ? sampleSize : undefined,
      });
      onClose();
      onStarted(res, mode);
    } catch (err: unknown) {
      const msg =
        err instanceof Error ? err.message : tr('Ошибка запуска разбора', 'Failed to start analysis');
      onNotify?.('bad', msg);
      setPreviewErr(msg);
    } finally {
      setStarting(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={() => !starting && onClose()}
      title={tr('Разбор спота в Вычитке', 'Spot Analysis in Vychitka')}
      size="wide"
      footer={
        <>
          <button type="button" className="pd-btn sm" disabled={starting} onClick={onClose}>
            {tr('Отмена', 'Cancel')}
          </button>
          <button
            type="button"
            className="pd-btn sm gold"
            disabled={!canStart}
            onClick={() => void handleStart()}
          >
            <Sparkles size={13} />
            {starting
              ? tr('Запуск…', 'Starting…')
              : mode === 'study_all'
                ? tr(
                    `Запустить изучение (${fmtInt(preview?.eligible_hands ?? 0)} рук)`,
                    `Study Spot (${fmtInt(preview?.eligible_hands ?? 0)} hands)`
                  )
                : tr(
                    `Найти ошибки (${fmtInt(preview?.mistakes_will_send ?? 0)} рук)`,
                    `Find Mistakes (${fmtInt(preview?.mistakes_will_send ?? 0)} hands)`
                  )}
          </button>
        </>
      }
    >
      <div className="bul-spot-modal">
        <div className="bul-spot-row">
          <label className="bul-spot-field" style={{ flex: '1 1 260px' }}>
            <span>{tr('Название набора', 'Study Set Name')}</span>
            <input
              className="pd-input"
              value={setName}
              onChange={(e) => setSetName(e.target.value)}
              placeholder={tr('Например: ContBet River · Hero', 'e.g. ContBet River · Hero')}
            />
          </label>
          <div className="bul-spot-field" style={{ flex: '0 0 auto' }}>
            <span>{tr('Целевая улица', 'Focus Street')}</span>
            <div className="pd-seg sm">
              {STREET_CHOICES.map((st) => (
                <button
                  key={st.id || 'auto'}
                  type="button"
                  aria-pressed={focusStreet === st.id}
                  onClick={() => setFocusStreet(st.id)}
                >
                  {isRu ? st.ru : st.en}
                </button>
              ))}
            </div>
          </div>
        </div>

        <div className="bul-spot-sample-bar">
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            <Layers size={13} style={{ color: 'var(--accent)' }} />
            <span className="faint" style={{ fontSize: 12 }}>
              {tr('Выборка рук с известными картами:', 'Known-card sample size:')}
            </span>
            <div className="pd-seg sm">
              {SAMPLE_PRESETS.map((n) => (
                <button
                  key={n}
                  type="button"
                  aria-pressed={sampleSize === n}
                  disabled={loadingHands || starting}
                  onClick={() => setSampleSize(n)}
                >
                  {n}
                </button>
              ))}
            </div>
            {totalAvailableHands != null && totalAvailableHands > 0 ? (
              <span className="faint" style={{ fontSize: 11.5 }}>
                {tr(`всего в споте: ${fmtInt(totalAvailableHands)}`, `spot total: ${fmtInt(totalAvailableHands)}`)}
              </span>
            ) : null}
          </div>
          {loadingHands || previewLoading ? (
            <span className="faint" style={{ fontSize: 11.5 }}>
              {tr('Подсчёт рук…', 'Scanning hands…')}
            </span>
          ) : null}
        </div>

        {preview ? (
          <div className="bul-spot-stats-strip">
            <span>
              {tr('Отобрано:', 'Loaded:')} <b>{fmtInt(preview.total_input_hands)}</b>
            </span>
            <span>
              {tr('Подходят (MTT NLH с картами):', 'Eligible (MTT NLH w/ cards):')}{' '}
              <b>{fmtInt(preview.eligible_hands)}</b>
            </span>
            {preview.skipped_no_cards > 0 ? (
              <span className="faint">
                {tr(`без карт: ${fmtInt(preview.skipped_no_cards)}`, `no cards: ${fmtInt(preview.skipped_no_cards)}`)}
              </span>
            ) : null}
            {preview.skipped_non_mtt_or_plo > 0 ? (
              <span className="faint">
                {tr(`не MTT NLH: ${fmtInt(preview.skipped_non_mtt_or_plo)}`, `non-MTT NLH: ${fmtInt(preview.skipped_non_mtt_or_plo)}`)}
              </span>
            ) : null}
            {preview.skipped_rit > 0 ? (
              <span className="faint">
                {tr(`RIT/2x: ${fmtInt(preview.skipped_rit)}`, `RIT/2x: ${fmtInt(preview.skipped_rit)}`)}
              </span>
            ) : null}
            {preview.skipped_no_decision > 0 ? (
              <span className="faint">
                {tr(`без хода: ${fmtInt(preview.skipped_no_decision)}`, `no decision: ${fmtInt(preview.skipped_no_decision)}`)}
              </span>
            ) : null}
          </div>
        ) : null}

        <div className="bul-spot-modes" role="radiogroup" aria-label={tr('Цель анализа спота', 'Analysis purpose')}>
          <button
            type="button"
            role="radio"
            aria-checked={mode === 'study_all'}
            className={`bul-spot-mode-card ${mode === 'study_all' ? 'active' : ''}`}
            onClick={() => {
              setMode('study_all');
              setModeTouched(true);
            }}
          >
            <div className="bul-spot-mode-head">
              <span className="bul-spot-mode-title">
                <BookOpen size={14} />
                {tr('Изучение спота · Все ходы моделей', 'Spot Study · All Model Actions')}
              </span>
              {preview?.recommended_mode === 'study_all' ? (
                <span className="pd-badge gold" style={{ fontSize: 10 }}>
                  {tr('Рекомендуется', 'Recommended')}
                </span>
              ) : null}
            </div>
            <p className="bul-spot-mode-desc">
              {tr(
                'Разбирает каждую руку через /evaluate (оставляя и верные OK-решения), строит средние частоты моделей и не загрязняет ваш личный кабинет.',
                'Evaluates every hand (retaining OK decisions), computes arithmetic-mean model frequencies, and never pollutes your personal cabinet.'
              )}
            </p>
            {preview ? (
              <div className="bul-spot-mode-meta">
                <div>
                  {tr('Уже в локальном кэше (бесплатно):', 'Cached locally (free):')}{' '}
                  <b>{fmtInt(preview.cached_eval_hands)}</b>
                </div>
                <div>
                  {tr('Новых к оценке:', 'To evaluate:')}{' '}
                  <b>{fmtInt(preview.capped_evaluate_hands)}</b>
                  {' · '}
                  {preview.eval_left != null
                    ? tr(
                        `списание: ${fmtInt(preview.study_all_cost_hands)} eval (остаток: ${fmtInt(preview.eval_left)})`,
                        `cost: ${fmtInt(preview.study_all_cost_hands)} eval (${fmtInt(preview.eval_left)} left)`
                      )
                    : tr(
                        `списание: ${fmtInt(preview.study_all_cost_hands)} рук (${fmtInt(preview.capped_evaluate_hands)}×${preview.evaluate_price_hands} из ${preview.hands_left != null ? fmtInt(preview.hands_left) : '--'})`,
                        `cost: ${fmtInt(preview.study_all_cost_hands)} hands (${fmtInt(preview.capped_evaluate_hands)}×${preview.evaluate_price_hands} of ${preview.hands_left != null ? fmtInt(preview.hands_left) : '--'})`
                      )}
                </div>
                <div className="faint">
                  <Compass size={11} style={{ verticalAlign: -1, marginRight: 4 }} />
                  {tr('Время:', 'ETA:')} {fmtEta(preview.study_all_eta_seconds, isRu)} ·{' '}
                  {tr('мгновенно без очереди', 'no upload queue')}
                </div>
              </div>
            ) : null}
          </button>

          <button
            type="button"
            role="radio"
            aria-checked={mode === 'mistakes'}
            className={`bul-spot-mode-card ${mode === 'mistakes' ? 'active' : ''}`}
            onClick={() => {
              setMode('mistakes');
              setModeTouched(true);
            }}
          >
            <div className="bul-spot-mode-head">
              <span className="bul-spot-mode-title">
                <Target size={14} />
                {tr('Поиск ошибок (<20%)', 'Find Mistakes (<20%)')}
              </span>
              {preview?.recommended_mode === 'mistakes' ? (
                <span className="pd-badge gold" style={{ fontSize: 10 }}>
                  {tr('Ваш кабинет', 'Your Cabinet')}
                </span>
              ) : null}
            </div>
            <p className="bul-spot-mode-desc">
              {tr(
                'Пакетная загрузка в Вычитку по цене 1×. Сохраняет только решения с отклонением от моделей ниже 20%.',
                'Batch Vychitka upload at 1× cost. Stores only decisions below 20% model probability.'
              )}
            </p>
            {preview ? (
              <div className="bul-spot-mode-meta">
                <div>
                  {tr('Новых к отправке:', 'New to send:')}{' '}
                  <b>{fmtInt(preview.mistakes_will_send)}</b>
                </div>
                <div className="faint">
                  {tr('Уже проверялись:', 'Already checked:')}{' '}
                  {fmtInt(preview.mistakes_already_sent)}
                  {!preview.is_cabinet_owner
                    ? tr(' · чужой игрок (кабинет не вычитается)', ' · opponent (cabinet excluded)')
                    : preview.mistakes_already_in_cabinet > 0
                      ? preview.cabinet_school_auto_upload
                        ? tr(
                            ` · в кабинете школы: ${fmtInt(preview.mistakes_already_in_cabinet)}`,
                            ` · in school cabinet: ${fmtInt(preview.mistakes_already_in_cabinet)}`
                          )
                        : tr(
                            ` · в кабинете: ${fmtInt(preview.mistakes_already_in_cabinet)}`,
                            ` · in cabinet: ${fmtInt(preview.mistakes_already_in_cabinet)}`
                          )
                      : null}
                </div>
              </div>
            ) : null}
          </button>
        </div>

        {mode === 'mistakes' && preview ? (
          <div className="bul-spot-dest-box">
            {preview.is_cabinet_owner ? (
              <div className="faint" style={{ fontSize: 12 }}>
                {tr(
                  `Назначение: ваш кабинет bulochka.gg (${preview.subject_label}).`,
                  `Destination: your bulochka.gg cabinet (${preview.subject_label}).`
                )}
              </div>
            ) : preview.coach_mode ? (
              <label className="bul-spot-field">
                <span>{tr('Режим тренера — профиль ученика на bulochka.gg', 'Coach Mode — student profile on bulochka.gg')}</span>
                <input
                  className="pd-input"
                  value={coachPlayer}
                  onChange={(e) => setCoachPlayer(e.target.value)}
                  placeholder={tr('Ник ученика (оставьте пустым для своего кабинета)', 'Student profile (empty = own cabinet)')}
                />
              </label>
            ) : (
              <div className="bul-spot-warn">
                <AlertTriangle size={14} style={{ flexShrink: 0, marginTop: 1 }} />
                <span>
                  {tr(
                    `Выбран чужой игрок «${preview.subject_label}». При запуске поиска ошибок без режима тренера они попадут в ваш личный кабинет bulochka.gg — если нужно изучить спот, выберите «Изучение спота» выше.`,
                    `"${preview.subject_label}" is another player. Without Coach Mode, batch mistake uploads go into your personal bulochka.gg cabinet — choose "Spot Study" above to study the spot cleanly.`
                  )}
                </span>
              </div>
            )}
            <label className="bul-check-inline" style={{ fontSize: 12 }}>
              <input
                type="checkbox"
                checked={includeAlreadySent}
                onChange={(e) => setIncludeAlreadySent(e.target.checked)}
              />
              {tr('Включить уже отправлявшиеся ранее раздачи', 'Include already-uploaded hands')}
            </label>
          </div>
        ) : null}

        {previewErr ? (
          <div className="bul-spot-warn bad">
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span>{previewErr}</span>
          </div>
        ) : mode === 'study_all' && preview?.study_warning ? (
          <div className="bul-spot-warn">
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span>{preview.study_warning}</span>
          </div>
        ) : mode === 'mistakes' && preview?.mistakes_warning ? (
          <div className="bul-spot-warn">
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span>{preview.mistakes_warning}</span>
          </div>
        ) : !connected ? (
          <div className="bul-spot-warn">
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span>{tr('Подключите API-ключ bulochka.gg в Настройках.', 'Connect your bulochka.gg API key in Settings.')}</span>
          </div>
        ) : null}
      </div>
    </Modal>
  );
};
