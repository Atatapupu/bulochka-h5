import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import { Link2, MessageSquare, Pin, PinOff, Sparkles } from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaHandAskRecord,
  BulochkaHandStateResponse,
  BulochkaStatusDto,
  HandDetailResponse,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { initAppZoom } from '../../utils/appZoom';
import { fmtInt } from '../../utils/format';
import { hydrateUiPrefsFromServer } from '../../utils/uiPrefs';
import { ToastStack, type ToastMessage } from '../Modal';
import {
  BulochkaAskComposer,
  BulochkaAskThreadList,
  BulochkaFontControls,
  BulochkaHandSummaryStrip,
  BulochkaModelPillsRow,
} from './BulochkaHandPanel';
import {
  type ActiveBulochkaHandTarget,
  broadcastBulochkaAskUpdated,
  bulochkaHandTargetKey,
  subscribeBulochkaAskSync,
  useBulochkaAskFontPx,
} from './bulochkaAskSync';
import {
  DEFAULT_BULOCHKA_MODELS,
  RETIRED_BULOCHKA_MODELS,
  normalizeBulochkaAskModel,
} from './bulochkaModels';

function parseAskWindowParams(): {
  target: ActiveBulochkaHandTarget;
  windowId: number | null;
} {
  const sp = new URLSearchParams(window.location.search);
  const srcRaw = sp.get('src');
  const cabId = sp.get('cab_id')?.trim() || null;
  const evalKey = sp.get('eval_key')?.trim() || null;
  const uidNum = Number(sp.get('hand_uid') ?? '0');
  const handUid = Number.isFinite(uidNum) && uidNum > 0 ? uidNum : null;
  const targetNum = Number(sp.get('target') ?? '0');
  const targetPlayerId = Number.isFinite(targetNum) && targetNum > 0 ? targetNum : null;
  const aliasNum = Number(sp.get('alias') ?? '0');
  const aliasId = Number.isFinite(aliasNum) && aliasNum > 0 ? aliasNum : null;
  const focusRaw = sp.get('focus_dec');
  const focusNum = focusRaw != null && focusRaw !== '' ? Number(focusRaw) : NaN;
  const focusDecIndex = Number.isFinite(focusNum) && focusNum >= 0 ? focusNum : null;
  const winRaw = sp.get('win_id');
  const winNum = winRaw != null && winRaw !== '' ? Number(winRaw) : NaN;
  const windowId = Number.isFinite(winNum) && winNum > 0 ? winNum : null;

  const src: 'local' | 'cabinet' | 'study' =
    srcRaw === 'cabinet' || (cabId && srcRaw !== 'local' && srcRaw !== 'study')
      ? 'cabinet'
      : srcRaw === 'study' || (evalKey && srcRaw !== 'local')
        ? 'study'
        : 'local';

  return {
    target: {
      src,
      handUid,
      targetPlayerId,
      aliasId,
      cabinetHandId: cabId,
      studyEvalKey: evalKey,
      focusDecIndex,
      dbPath: sp.get('db_path')?.trim() || null,
      dbUuid: sp.get('db_uuid')?.trim() || null,
    },
    windowId,
  };
}

export const DetachedBulochkaAskWindow: React.FC = () => {
  const { lang, tr } = useI18n();
  const instanceId = useId();
  const initial = useMemo(() => parseAskWindowParams(), []);
  const windowId = initial.windowId;

  const [activeTarget, setActiveTarget] = useState<ActiveBulochkaHandTarget>(initial.target);
  const [followHand, setFollowHand] = useState(true);
  const [pinned, setPinned] = useState(false);
  const [fontPx, setFontPx] = useBulochkaAskFontPx();

  const [bulochkaStatus, setBulochkaStatus] = useState<BulochkaStatusDto | null>(null);
  const [handDetail, setHandDetail] = useState<HandDetailResponse | null>(null);
  const [handState, setHandState] = useState<BulochkaHandStateResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [errorText, setErrorText] = useState<string | null>(null);

  const [askModel, setAskModel] = useState<string>('neon');
  const [draftsByKey, setDraftsByKey] = useState<Record<string, { q: string; f: string }>>({});
  const [asking, setAsking] = useState(false);
  const [toasts, setToasts] = useState<ToastMessage[]>([]);

  const pollTimerRef = useRef<number | null>(null);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const reqSeqRef = useRef(0);
  const askReqSeqRef = useRef(0);
  const activeKey = useMemo(() => bulochkaHandTargetKey(activeTarget), [activeTarget]);
  const activeKeyRef = useRef(activeKey);
  activeKeyRef.current = activeKey;

  const question = draftsByKey[activeKey]?.q ?? '';
  const followupText = draftsByKey[activeKey]?.f ?? '';
  const setQuestion = useCallback(
    (next: string) => {
      const k = activeKeyRef.current;
      if (!k) return;
      setDraftsByKey((prev) => ({ ...prev, [k]: { q: next, f: prev[k]?.f ?? '' } }));
    },
    []
  );
  const setFollowupText = useCallback(
    (next: string) => {
      const k = activeKeyRef.current;
      if (!k) return;
      setDraftsByKey((prev) => ({ ...prev, [k]: { q: prev[k]?.q ?? '', f: next } }));
    },
    []
  );

  useEffect(() => {
    askReqSeqRef.current += 1;
    setHandState(null);
    setHandDetail(null);
    setErrorText(null);
    setLoading(Boolean(activeKey));
    setAsking(false);
  }, [activeKey]);

  const notify = useCallback((tone: ToastMessage['tone'], text: string) => {
    const id = Date.now() + Math.floor(Math.random() * 1000);
    setToasts((prev) => [...prev.slice(-3), { id, tone, text }]);
    window.setTimeout(() => {
      setToasts((prev) => prev.filter((t) => t.id !== id));
    }, 3600);
  }, []);

  useEffect(() => {
    let alive = true;
    const stopZoom = initAppZoom();
    void api
      .getSettings()
      .then((s) => {
        if (alive) hydrateUiPrefsFromServer(s.ui_prefs);
      })
      .catch(() => {});
    api
      .bulochkaStatus()
      .then((st) => {
        if (!alive) return;
        setBulochkaStatus(st);
        if (st.ask_model) setAskModel(normalizeBulochkaAskModel(st.ask_model));
      })
      .catch(() => {});
    return () => {
      alive = false;
      if (typeof stopZoom === 'function') stopZoom();
    };
  }, []);

  const loadTargetData = useCallback(
    async (target: ActiveBulochkaHandTarget, signal?: AbortSignal, silent = false) => {
      const targetKey = bulochkaHandTargetKey(target);
      if (!targetKey) {
        setLoading(false);
        setErrorText(tr('Раздача не выбрана', 'No hand selected'));
        return;
      }
      if (!silent) {
        setLoading(true);
        setErrorText(null);
      }
      const seq = ++reqSeqRef.current;
      try {
        const cabId = target.cabinetHandId?.trim() || null;
        const studyKey = target.studyEvalKey?.trim() || null;
        let stRes: BulochkaHandStateResponse;
        let handRes: HandDetailResponse | null;
        if (target.src === 'cabinet' && cabId) {
          [stRes, handRes] = await Promise.all([
            api.bulochkaCabinetHandState(cabId, signal),
            api.bulochkaCabinetHand(cabId, signal).catch(() => null),
          ]);
        } else if (target.src === 'study' && studyKey) {
          [stRes, handRes] = await Promise.all([
            api.bulochkaStudyHandState(studyKey, signal),
            api.bulochkaStudyHand(studyKey, signal).catch(() => null),
          ]);
        } else {
          const explicitDbUuid = target.dbUuid?.trim() || null;
          if (explicitDbUuid) {
            [stRes, handRes] = await Promise.all([
              api.bulochkaHandState(
                target.handUid ?? 0,
                target.targetPlayerId ?? null,
                signal,
                target.aliasId ?? null,
                explicitDbUuid
              ),
              api
                .getHand(target.handUid ?? 0, target.targetPlayerId ?? null, signal, target.aliasId ?? null)
                .catch(() => null),
            ]);
            if (signal?.aborted || reqSeqRef.current !== seq) return;
            if (stRes.db_uuid?.trim() !== explicitDbUuid) {
              setHandState(null);
              setHandDetail(null);
              setErrorText(
                tr(
                  'База раздачи изменилась — выберите раздачу заново',
                  'Hand database changed — reselect this hand'
                )
              );
              return;
            }
            if (handRes?.db_uuid && handRes.db_uuid.trim() !== explicitDbUuid) {
              setHandState(null);
              setHandDetail(null);
              setErrorText(
                tr(
                  'База раздачи изменилась — выберите раздачу заново',
                  'Hand database changed — reselect this hand'
                )
              );
              return;
            }
            if (handRes?.db_uuid?.trim() !== explicitDbUuid) {
              handRes = null;
            }
          } else {
            handRes = await api
              .getHand(target.handUid ?? 0, target.targetPlayerId ?? null, signal, target.aliasId ?? null)
              .catch(() => null);
            if (signal?.aborted || reqSeqRef.current !== seq) return;
            const pinnedDbUuid = handRes?.db_uuid?.trim() || null;
            if (!pinnedDbUuid) {
              setHandState(null);
              setHandDetail(null);
              setErrorText(
                tr(
                  'Не удалось определить базу раздачи — выберите раздачу заново',
                  'Could not verify hand database — reselect this hand'
                )
              );
              return;
            }
            stRes = await api.bulochkaHandState(
              target.handUid ?? 0,
              target.targetPlayerId ?? null,
              signal,
              target.aliasId ?? null,
              pinnedDbUuid
            );
            if (signal?.aborted || reqSeqRef.current !== seq) return;
            if (stRes.db_uuid?.trim() !== pinnedDbUuid) {
              setHandState(null);
              setHandDetail(null);
              setErrorText(
                tr(
                  'База раздачи изменилась — выберите раздачу заново',
                  'Hand database changed — reselect this hand'
                )
              );
              return;
            }
          }
        }
        if (signal?.aborted || reqSeqRef.current !== seq) return;
        setHandState(stRes);
        setHandDetail(handRes);
      } catch (err: unknown) {
        if (!signal?.aborted && !silent && reqSeqRef.current === seq) {
          setErrorText(
            err instanceof Error
              ? err.message
              : tr('Не удалось загрузить переписку', 'Failed to load conversation')
          );
        }
      } finally {
        if (!signal?.aborted && reqSeqRef.current === seq) {
          setLoading(false);
        }
      }
    },
    [tr]
  );

  useEffect(() => {
    const ac = new AbortController();
    void loadTargetData(activeTarget, ac.signal, false);
    return () => ac.abort();
  }, [activeTarget, loadTargetData]);

  useEffect(() => {
    return subscribeBulochkaAskSync((ev) => {
      if (ev.type === 'active-hand' && followHand) {
        const nextKey = bulochkaHandTargetKey(ev.target);
        if (!nextKey) return;
        setActiveTarget((prev) => {
          const prevKey = bulochkaHandTargetKey(prev);
          if (
            prevKey === nextKey &&
            (ev.target.focusDecIndex ?? null) === (prev.focusDecIndex ?? null)
          ) {
            return prev;
          }
          return ev.target;
        });
      } else if (
        ev.type === 'ask-updated' &&
        ev.handKey === activeKeyRef.current &&
        ev.sourceId !== instanceId
      ) {
        void loadTargetData(activeTarget, undefined, true);
      }
    });
  }, [followHand, instanceId, activeTarget, loadTargetData]);

  const runningAskIds = useMemo(
    () => (handState?.asks ?? []).filter((a) => a.status === 'running').map((a) => a.ask_id),
    [handState?.asks]
  );
  const runningAskKey = runningAskIds.join(',');

  useEffect(() => {
    if (!runningAskKey) return;
    let cancelled = false;
    const curKey = activeKey;
    const tick = async () => {
      for (const id of runningAskKey.split(',')) {
        try {
          const updated = await api.bulochkaGetAsk(id);
          if (cancelled) return;
          if (activeKeyRef.current === curKey) {
            setHandState((prev) =>
              prev
                ? {
                    ...prev,
                    asks: prev.asks.map((a) => (a.ask_id === updated.ask_id ? updated : a)),
                  }
                : prev
            );
          }
          if (updated.status !== 'running') {
            broadcastBulochkaAskUpdated(curKey, instanceId);
          }
        } catch {
          // retry next tick
        }
      }
      if (!cancelled) {
        pollTimerRef.current = window.setTimeout(() => void tick(), 2500);
      }
    };
    pollTimerRef.current = window.setTimeout(() => void tick(), 2000);
    return () => {
      cancelled = true;
      if (pollTimerRef.current != null) window.clearTimeout(pollTimerRef.current);
    };
  }, [runningAskKey, activeKey, instanceId]);

  const handleTogglePin = async () => {
    if (windowId == null) return;
    const next = !pinned;
    try {
      await api.pinDetachedWindow(windowId, next);
      setPinned(next);
    } catch {
      // ignore host failures
    }
  };

  const effectiveDbUuid = activeTarget.dbUuid?.trim() || handState?.db_uuid?.trim() || null;

  const handleAsk = async (threadId?: string | null, customText?: string) => {
    const rawSubmitted = customText ?? (threadId ? followupText : question);
    const q = rawSubmitted.trim();
    if (threadId && !q) return;
    const curKey = activeKey;
    const target = activeTarget;
    const cabId = target.cabinetHandId?.trim() || null;
    const studyKey = target.studyEvalKey?.trim() || null;
    const reqDbUuid = target.dbUuid?.trim() || handState?.db_uuid?.trim() || null;
    if (!(target.src === 'cabinet' && cabId) && !(target.src === 'study' && studyKey)) {
      if (!reqDbUuid || Boolean(errorText)) {
        notify(
          'bad',
          tr(
            'База раздачи изменилась или состояние не загружено — выберите раздачу заново',
            'Hand database changed or state failed to load — reselect this hand'
          )
        );
        return;
      }
    }
    const askSeq = ++askReqSeqRef.current;
    setAsking(true);
    try {
      const eff = bulochkaStatus?.ask_effort || 'high';
      const rec =
        target.src === 'cabinet' && cabId
          ? await api.bulochkaCabinetHandAsk(cabId, {
              question: q || null,
              model: askModel,
              effort: eff,
              lang,
              thread_id: threadId ?? null,
              focus_dec_index: target.focusDecIndex ?? null,
            })
          : target.src === 'study' && studyKey
            ? await api.bulochkaStudyHandAsk(studyKey, {
                question: q || null,
                model: askModel,
                effort: eff,
                lang,
                thread_id: threadId ?? null,
                focus_dec_index: target.focusDecIndex ?? null,
              })
            : await api.bulochkaAskHand(target.handUid ?? 0, {
                target_player_id: target.targetPlayerId ?? null,
                alias_id: target.aliasId ?? null,
                expected_db_uuid: reqDbUuid,
                question: q || null,
                model: askModel,
                effort: eff,
                lang,
                thread_id: threadId ?? null,
                focus_dec_index: target.focusDecIndex ?? null,
              });
      broadcastBulochkaAskUpdated(curKey, instanceId);
      if (askReqSeqRef.current !== askSeq || activeKeyRef.current !== curKey) return;
      setDraftsByKey((prev) => {
        const cur = prev[curKey] ?? { q: '', f: '' };
        if (threadId) {
          if (cur.f !== rawSubmitted) return prev;
          return { ...prev, [curKey]: { q: cur.q, f: '' } };
        }
        if (cur.q !== rawSubmitted) return prev;
        return { ...prev, [curKey]: { q: '', f: cur.f } };
      });
      setHandState((prev) => (prev ? { ...prev, asks: [...prev.asks, rec] } : prev));
      window.setTimeout(() => {
        if (scrollRef.current) {
          scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
        }
      }, 40);
    } catch (err: unknown) {
      if (askReqSeqRef.current === askSeq && activeKeyRef.current === curKey) {
        notify(
          'bad',
          err instanceof Error ? err.message : tr('Не удалось спросить Булочку', 'Failed to ask Bulochka')
        );
      }
    } finally {
      if (askReqSeqRef.current === askSeq && activeKeyRef.current === curKey) {
        setAsking(false);
      }
    }
  };

  const acc = bulochkaStatus?.account ?? null;
  const trial = acc?.trial ?? null;
  const connected = Boolean(bulochkaStatus?.connected);
  const rawModelsList = acc?.ask_models?.length ? acc.ask_models : DEFAULT_BULOCHKA_MODELS;
  const activeFilteredModels = rawModelsList.filter(
    (m) => !RETIRED_BULOCHKA_MODELS.has(m.id.toLowerCase())
  );
  const modelsList = activeFilteredModels.length ? activeFilteredModels : DEFAULT_BULOCHKA_MODELS;
  const trialAllowed =
    trial?.active && trial.ask_models_allowed.length > 0
      ? new Set(trial.ask_models_allowed)
      : null;
  const selectedModelObj = modelsList.find((m) => m.id === askModel) ?? modelsList[0];

  const asks: BulochkaHandAskRecord[] = handState?.asks ?? [];
  const lastThreadId = asks.length > 0 ? asks[asks.length - 1].thread_id : '';
  const elig = handState?.eligibility ?? null;

  return (
    <div className="bul-detached-ask">
      <header className="bul-detached-head">
        <div style={{ display: 'grid', gap: 5, minWidth: 0, flex: '1 1 260px' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            <span className="bul-brand-pill">
              <Sparkles size={11} />
              {tr('Спросить Булочку', 'Ask Bulochka')}
            </span>
            {acc?.credits_balance != null ? (
              <span className="faint" style={{ fontSize: 11.5 }}>
                {tr('Кредиты:', 'Credits:')}{' '}
                <b style={{ color: acc.credits_balance <= 0 ? 'var(--a-allin)' : 'var(--text)' }}>
                  {fmtInt(acc.credits_balance)}
                </b>
              </span>
            ) : null}
          </div>
          <BulochkaHandSummaryStrip
            hand={handDetail}
            fallbackSummary={activeTarget.summary}
          />
        </div>

        <div className="bul-ask-head-tools">
          <BulochkaFontControls fontPx={fontPx} onChange={setFontPx} />
          <button
            type="button"
            className={`pd-btn sm ${followHand ? 'active' : 'ghost'}`}
            onClick={() => setFollowHand((v) => !v)}
            title={tr(
              'Автоматически переключаться на открытую раздачу в основном окне',
              'Automatically follow the selected hand in the main window'
            )}
          >
            <Link2 size={12} />
            <span>{tr('Следовать за раздачей', 'Follow hand')}</span>
          </button>
          {windowId != null ? (
            <button
              type="button"
              className={`pd-btn sm icon-only ${pinned ? 'active' : 'ghost'}`}
              onClick={() => void handleTogglePin()}
              title={
                pinned
                  ? tr('Открепить окно поверх всех окон', 'Unpin from always on top')
                  : tr('Закрепить поверх всех окон', 'Pin always on top')
              }
              aria-label={tr('Поверх всех окон', 'Always on top')}
            >
              {pinned ? <PinOff size={13} /> : <Pin size={13} />}
            </button>
          ) : null}
        </div>
      </header>

      <div ref={scrollRef} className="bul-detached-body">
        {loading && !handState ? (
          <div className="pd-empty" style={{ margin: 'auto' }}>
            {tr('Загрузка раздачи и переписки…', 'Loading hand and conversation…')}
          </div>
        ) : errorText && asks.length === 0 ? (
          <div className="pd-empty" style={{ margin: 'auto', color: 'var(--a-allin)' }}>
            {errorText}
          </div>
        ) : asks.length > 0 ? (
          <>
            {errorText ? (
              <div style={{ color: 'var(--a-allin)', fontSize: 12, padding: '8px 10px' }}>
                {errorText}
              </div>
            ) : null}
            <BulochkaAskThreadList asks={asks} fontPx={fontPx} />
          </>
        ) : (
          <div className="bul-detached-empty">
            <MessageSquare size={22} style={{ color: 'var(--accent)', opacity: 0.75 }} />
            <div style={{ fontWeight: 600 }}>
              {tr('Ветка по этой раздаче пока пуста', 'No questions on this hand yet')}
            </div>
            <div className="faint" style={{ fontSize: Math.max(12, fontPx - 1) }}>
              {tr(
                'Напишите вопрос ниже — ответы Булочки, таблицы и уточнения удобно читать здесь на весь экран или поверх реплеера.',
                'Ask below — Bulochka replies, tables, and follow-ups stay easy to read across the full window.'
              )}
            </div>
          </div>
        )}
      </div>

      <footer className="bul-detached-foot">
        <BulochkaModelPillsRow
          modelsList={modelsList}
          askModel={askModel}
          onSelectModel={setAskModel}
          trialAllowed={trialAllowed}
          lang={lang}
        />
        <BulochkaAskComposer
          asksCount={asks.length}
          lastThreadId={lastThreadId}
          question={question}
          onQuestionChange={setQuestion}
          followupText={followupText}
          onFollowupChange={setFollowupText}
          asking={asking}
          connected={connected}
          canAsk={!loading && !errorText && (activeTarget.src !== 'local' || Boolean(effectiveDbUuid)) && (elig == null || elig.can_ask)}
          creditsCost={selectedModelObj.credits}
          onSubmit={(tid, text) => void handleAsk(tid, text)}
          maxHeightPx={200}
        />
      </footer>

      <ToastStack
        toasts={toasts}
        onDismiss={(id) => setToasts((prev) => prev.filter((t) => t.id !== id))}
      />
    </div>
  );
};
