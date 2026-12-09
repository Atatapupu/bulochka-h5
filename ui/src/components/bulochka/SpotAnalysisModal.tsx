import React, { useEffect, useRef, useState } from 'react';
import { AlertTriangle, BookOpen, Compass, ExternalLink, Sparkles, Target } from 'lucide-react';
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
import { BulochkaLimitBar, BulochkaQuotaNotice } from './BulochkaQuotaBar';
import { openBulochkaTopup, recommendVychitkaTopupTab } from './bulochkaModels';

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
  const trRef = useRef(tr);
  trRef.current = tr;

  const [setName, setSetName] = useState<string>('');
  const [focusStreet, setFocusStreet] = useState<string>('');
  const [mode, setMode] = useState<StudySetMode>('mistakes');
  const [modeTouched, setModeTouched] = useState<boolean>(false);
  const [mistakesLimit, setMistakesLimit] = useState<number | null>(null);
  const [studyLimit, setStudyLimit] = useState<number>(50);
  const [coachPlayer, setCoachPlayer] = useState<string>('');
  const [includeAlreadySent, setIncludeAlreadySent] = useState<boolean>(false);

  const [handUids, setHandUids] = useState<number[]>(initialHandUids);
  const [handsReady, setHandsReady] = useState<boolean>(false);
  const [loadingHands, setLoadingHands] = useState<boolean>(false);
  const [preview, setPreview] = useState<StudySetPreviewResponse | null>(null);
  const [previewLoading, setPreviewLoading] = useState<boolean>(false);
  const [previewErr, setPreviewErr] = useState<string | null>(null);
  const [starting, setStarting] = useState<boolean>(false);

  const handsAbortRef = useRef<AbortController | null>(null);
  const previewAbortRef = useRef<AbortController | null>(null);
  const mistakesTouchedRef = useRef<boolean>(false);
  const studyTouchedRef = useRef<boolean>(false);
  const initialHandUidsRef = useRef(initialHandUids);
  initialHandUidsRef.current = initialHandUids;
  const totalAvailRef = useRef(totalAvailableHands);
  totalAvailRef.current = totalAvailableHands;
  const fetchKnownRef = useRef(fetchKnownHandUids);
  fetchKnownRef.current = fetchKnownHandUids;
  const sessionKey = `${rawFocusStreet ?? ''}|${spotTitle}|${statId ?? ''}|${subjectLabel}`;

  useEffect(() => {
    if (!open) {
      handsAbortRef.current?.abort();
      previewAbortRef.current?.abort();
      setHandsReady(false);
      return;
    }

    const street = inferInitialStreet(rawFocusStreet, spotTitle, statId);
    const hasSubjectInTitle =
      subjectLabel && spotTitle.toLowerCase().includes(subjectLabel.toLowerCase());
    const cleanTitle = spotTitle.trim() || trRef.current('Разбор спота', 'Spot Analysis');
    setSetName(hasSubjectInTitle || !subjectLabel ? cleanTitle : `${cleanTitle} · ${subjectLabel}`);
    setFocusStreet(street);
    setMode('mistakes');
    setModeTouched(false);
    setMistakesLimit(null);
    setStudyLimit(50);
    mistakesTouchedRef.current = false;
    studyTouchedRef.current = false;
    setCoachPlayer('');
    setIncludeAlreadySent(false);
    setPreview(null);
    setPreviewErr(null);

    const fallbackUids = initialHandUidsRef.current;
    const fetcher = fetchKnownRef.current;
    if (!fetcher) {
      setHandUids(fallbackUids);
      setLoadingHands(false);
      setHandsReady(true);
      return;
    }

    handsAbortRef.current?.abort();
    const ac = new AbortController();
    handsAbortRef.current = ac;
    setHandsReady(false);
    setLoadingHands(true);
    const totalAvail = totalAvailRef.current;
    const fetchTarget =
      totalAvail != null && totalAvail > 0 ? Math.min(50_000, totalAvail) : 20_000;
    fetcher(fetchTarget, ac.signal)
      .then((uids) => {
        if (ac.signal.aborted) return;
        setHandUids(uids.length > 0 ? uids : initialHandUidsRef.current);
        setHandsReady(true);
      })
      .catch(() => {
        if (!ac.signal.aborted) {
          setHandUids(initialHandUidsRef.current);
          setHandsReady(true);
        }
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoadingHands(false);
      });

    return () => ac.abort();
  }, [open, sessionKey, rawFocusStreet, spotTitle, statId, subjectLabel]);

  const activeMaxHands: number | null = mode === 'study_all' ? studyLimit : mistakesLimit;

  useEffect(() => {
    if (!open || !handsReady) return;
    previewAbortRef.current?.abort();
    const ac = new AbortController();
    previewAbortRef.current = ac;
    setPreviewLoading(true);
    setPreviewErr(null);

    const requestMax =
      mode === 'study_all'
        ? studyLimit
        : mistakesLimit;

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
          max_hands: requestMax ?? undefined,
        },
        ac.signal
      )
      .then((res) => {
        if (ac.signal.aborted) return;
        setPreview(res);

        if (!modeTouched) {
          setMode(res.recommended_mode);
        }
        const hl = res.hands_left ?? bulochkaStatus?.account?.hands_left ?? null;
        if (
          !mistakesTouchedRef.current &&
          hl != null &&
          hl > 0 &&
          res.mistakes_new_to_send > hl
        ) {
          mistakesTouchedRef.current = true;
          setMistakesLimit(hl);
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
    handsReady,
    subject,
    filter,
    handUids,
    focusStreet,
    statId,
    coachPlayer,
    includeAlreadySent,
    mode,
    mistakesLimit,
    studyLimit,
    modeTouched,
    bulochkaStatus?.account?.hands_left,
    tr,
  ]);

  const connected = bulochkaStatus?.connected ?? true;
  const acc = bulochkaStatus?.account ?? null;
  const handsLeft = preview?.hands_left ?? acc?.hands_left ?? null;
  const evalLeft = preview?.eval_left ?? acc?.eval_left ?? acc?.trial?.eval_left ?? null;
  const evalPrice = Math.max(1, preview?.evaluate_price_hands ?? acc?.limits.evaluate_price_hands ?? 20);
  const usingEvalQuota = evalLeft != null;

  const studyCost = preview?.study_all_cost_hands ?? 0;
  const mistakesCost = preview?.mistakes_will_send ?? 0;

  const activeAvailable =
    mode === 'study_all' && usingEvalQuota ? evalLeft : handsLeft;
  const activeCost = mode === 'study_all' ? studyCost : mistakesCost;

  const maxStudyAffordable =
    mode === 'study_all'
      ? Math.min(
          500,
          Math.max(
            0,
            (preview?.cached_eval_hands ?? 0) +
              (usingEvalQuota
                ? (evalLeft ?? 0)
                : Math.floor((handsLeft ?? 0) / evalPrice))
          )
        )
      : null;

  const fitCap =
    mode === 'mistakes'
      ? handsLeft != null && handsLeft > 0
        ? handsLeft
        : null
      : maxStudyAffordable != null && maxStudyAffordable > 0
        ? maxStudyAffordable
        : null;

  const needsQuotaGuard =
    mode === 'mistakes'
      ? handsLeft != null && (handsLeft <= 0 || mistakesCost > handsLeft)
      : activeAvailable != null && activeCost > 0 && activeCost > activeAvailable;

  const topupTab = recommendVychitkaTopupTab(acc);

  const canStart =
    open &&
    connected &&
    handsReady &&
    !loadingHands &&
    !previewLoading &&
    !starting &&
    preview != null &&
    !needsQuotaGuard &&
    (mode === 'study_all' ? preview.eligible_hands > 0 : preview.mistakes_will_send > 0);

  const handleStart = async () => {
    if (!preview || starting || !canStart) return;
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
        max_hands: activeMaxHands ?? undefined,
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

  const spotTotalDisplay = totalAvailableHands != null && totalAvailableHands > 0
    ? totalAvailableHands
    : (preview?.total_input_hands ?? handUids.length);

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
          {needsQuotaGuard ? (
            <button
              type="button"
              className="pd-btn sm"
              disabled={starting}
              onClick={() => openBulochkaTopup(topupTab)}
            >
              <ExternalLink size={13} />
              {tr('Докупить на bulochka.gg', 'Top up on bulochka.gg')}
            </button>
          ) : null}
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

        {/* Step 1: Clear choice of goal BEFORE quantity presets */}
        <div className="bul-spot-modes" role="radiogroup" aria-label={tr('Цель анализа спота', 'Analysis purpose')}>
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
                {tr('Поиск ошибок (<20%) · 1×', 'Find Mistakes (<20%) · 1×')}
              </span>
              {preview?.recommended_mode === 'mistakes' ? (
                <span className="pd-badge gold" style={{ fontSize: 10 }}>
                  {tr('Ваш кабинет', 'Your Cabinet')}
                </span>
              ) : null}
            </div>
            <p className="bul-spot-mode-desc">
              {tr(
                'Пакетная проверка по цене 1 раздача за руку. Пропускает уже проверенные и сохраняет ошибки в ваш кабинет.',
                'Batch scan at 1× cost. Automatically skips previously analyzed hands and saves leaks to your cabinet.'
              )}
            </p>
            {preview ? (
              <div className="bul-spot-mode-meta">
                <div>
                  {tr('Новых в споте:', 'New in spot:')}{' '}
                  <b>{fmtInt(preview.mistakes_new_to_send)}</b>
                  {' · '}
                  {tr('К отправке:', 'Will send:')}{' '}
                  <b style={{ color: 'var(--accent)' }}>{fmtInt(preview.mistakes_will_send)}</b>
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
                {tr(`Изучение спота · ×${evalPrice}`, `Spot Study · ×${evalPrice}`)}
              </span>
              {preview?.recommended_mode === 'study_all' ? (
                <span className="pd-badge gold" style={{ fontSize: 10 }}>
                  {tr('Рекомендуется', 'Recommended')}
                </span>
              ) : null}
            </div>
            <p className="bul-spot-mode-desc">
              {tr(
                'Разбирает каждую руку через /evaluate (с верными OK-решениями), строит средние частоты моделей и не трогает кабинет.',
                'Evaluates every hand (including OK lines), computes arithmetic-mean model frequencies, and never touches your cabinet.'
              )}
            </p>
            {preview ? (
              <div className="bul-spot-mode-meta">
                <div>
                  {tr('В кэше (бесплатно):', 'Cached (free):')}{' '}
                  <b>{fmtInt(preview.cached_eval_hands)}</b>
                  {' · '}
                  {tr('К оценке:', 'To evaluate:')}{' '}
                  <b>{fmtInt(preview.capped_evaluate_hands)}</b>
                </div>
                <div className="faint">
                  <Compass size={11} style={{ verticalAlign: -1, marginRight: 4 }} />
                  {usingEvalQuota
                    ? tr(
                        `списание: ${fmtInt(studyCost)} eval`,
                        `cost: ${fmtInt(studyCost)} eval`
                      )
                    : tr(
                        `списание: ${fmtInt(studyCost)} разд.`,
                        `cost: ${fmtInt(studyCost)} hands`
                      )}{' '}
                  · {fmtEta(preview.study_all_eta_seconds, isRu)}
                </div>
              </div>
            ) : null}
          </button>
        </div>

        {/* Step 2: Mode-tailored exact hand count & presets */}
        {mode === 'mistakes' ? (
          <BulochkaLimitBar
            label={tr('Сколько новых рук отправить на поиск ошибок:', 'New hands to analyze for mistakes:')}
            presets={[100, 500, 2000]}
            allowAll
            allLabel={
              preview
                ? tr(
                    `Все (${fmtInt(includeAlreadySent ? (preview.mistakes_eligible_hands ?? preview.eligible_hands) : preview.mistakes_new_to_send)})`,
                    `All (${fmtInt(includeAlreadySent ? (preview.mistakes_eligible_hands ?? preview.eligible_hands) : preview.mistakes_new_to_send)})`
                  )
                : tr('Все новые', 'All new')
            }
            value={mistakesLimit}
            onChange={(next) => {
              mistakesTouchedRef.current = true;
              setMistakesLimit(next);
            }}
            balanceCap={handsLeft}
            maxValue={100_000}
            disabled={loadingHands || starting}
            rightMeta={
              loadingHands || previewLoading
                ? tr('Подсчёт рук…', 'Scanning…')
                : tr(`всего в споте: ${fmtInt(spotTotalDisplay)}`, `spot total: ${fmtInt(spotTotalDisplay)}`)
            }
          />
        ) : (
          <BulochkaLimitBar
            label={tr('Сколько рук разобрать в споте (до 500):', 'Hands to evaluate in spot (max 500):')}
            presets={[25, 50, 100, 200]}
            allowAll={false}
            value={studyLimit}
            onChange={(next) => {
              if (next != null) {
                studyTouchedRef.current = true;
                setStudyLimit(next);
              }
            }}
            balanceCap={maxStudyAffordable}
            maxValue={500}
            disabled={loadingHands || starting}
            rightMeta={
              loadingHands || previewLoading
                ? tr('Подсчёт рук…', 'Scanning…')
                : tr(`всего в споте: ${fmtInt(spotTotalDisplay)}`, `spot total: ${fmtInt(spotTotalDisplay)}`)
            }
          />
        )}

        {preview ? (
          <BulochkaQuotaNotice
            available={activeAvailable}
            cost={activeCost}
            unitWord={mode === 'study_all' && usingEvalQuota ? 'eval' : tr('рук', 'hands')}
            fitCap={fitCap}
            topupTab={topupTab}
            onFitToBalance={
              fitCap != null && fitCap > 0
                ? () => {
                    if (mode === 'mistakes') {
                      mistakesTouchedRef.current = true;
                      setMistakesLimit(fitCap);
                    } else {
                      studyTouchedRef.current = true;
                      setStudyLimit(fitCap);
                    }
                  }
                : undefined
            }
            extraLeft={
              <>
                <span>
                  {tr('С картами:', 'Loaded w/ cards:')} <b>{fmtInt(preview.total_input_hands)}</b>
                </span>
                <span>
                  {tr('Подходят NLH:', 'Eligible NLH:')}{' '}
                  <b>{fmtInt(preview.mistakes_eligible_hands ?? preview.eligible_hands)}</b>
                </span>
                {preview.skipped_no_cards > 0 ? (
                  <span className="faint">
                    {tr(`без карт: ${fmtInt(preview.skipped_no_cards)}`, `no cards: ${fmtInt(preview.skipped_no_cards)}`)}
                  </span>
                ) : null}
                {preview.skipped_non_mtt_or_plo > 0 ? (
                  <span className="faint">
                    {tr(`неподх. (анте/7-9max/PLO): ${fmtInt(preview.skipped_non_mtt_or_plo)}`, `unsupported (ante/7-9max/PLO): ${fmtInt(preview.skipped_non_mtt_or_plo)}`)}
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
              </>
            }
          />
        ) : loadingHands || previewLoading ? (
          <div className="bul-spot-sample-bar">
            <span className="faint" style={{ fontSize: 12 }}>
              {loadingHands
                ? tr('Загружаем руки спота с известными картами…', 'Loading spot hands with known cards…')
                : tr('Подсчёт выборки…', 'Scanning spot…')}
            </span>
          </div>
        ) : null}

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
