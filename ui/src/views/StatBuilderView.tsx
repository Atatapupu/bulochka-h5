import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Play, Plus, Trash2 } from 'lucide-react';
import { api } from '../api/client';
import type {
  FilterSpec,
  HandPreviewItemDto,
  PlainStatPreviewSpec,
  SizingBasis,
  StatCatalogItem,
  StatsPreviewResponse,
  SubjectSpec,
} from '../api/types';
import {
  actionColor,
  actionLabelRu,
  fmtInt,
  fmtRatioBp,
  fmtSignedBb,
} from '../utils/format';
import { CardRow } from '../components/CardTile';
import { PdSelect } from '../components/PdSelect';
import { useI18n } from '../i18n';

interface StatBuilderViewProps {
  subject: SubjectSpec;
  filter: FilterSpec | null;
  catalog: StatCatalogItem[];
  numericFields: string[];
  onOpenHand: (
    handUid: number,
    handList: number[],
    previews?: HandPreviewItemDto[],
    targetPlayerId?: number | null
  ) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

interface VisualLineStep {
  actor: 'H' | 'O1' | 'O2' | 'ANY';
  action: 'x' | 'b' | 'c' | 'r' | 'f' | 'a';
  street: 'pre' | 'flop' | 'turn' | 'river';
}

const ALL_POSITIONS = ['UTG', 'UTG+1', 'UTG+2', 'LJ', 'HJ', 'CO', 'BTN', 'SB', 'BB'];

const FIELD_LABELS_RU: Record<string, string> = {
  eff_stack: 'Эфф. стек (bb)',
  own_stack: 'Свой стек (bb)',
  eff_stack_vpiped: 'Эфф. стек вошедших (bb)',
  pairwise_stack: 'Попарный стек (bb)',
  starting_stack: 'Начальный стек (bb)',
  pot_before_bb: 'Банк до хода (bb)',
  street_initial_pot_bb: 'Нач. банк улицы (bb)',
  spr: 'SPR',
  to_call_bb: 'Сумма колла (bb)',
  amount_bb: 'Размер действия (bb)',
  effective_amount_bb: 'Эфф. размер ставки (bb)',
  open_to_bb: 'Опен-рейз (bb)',
  size_to_pot_pct: 'Размер (% банка)',
  size_to_pot_bp: 'Размер (б.п. банка)',
  raise_x: 'Множитель рейза (×)',
  facing_bet_bb: 'Ставка оппонента (bb)',
  n_bets: 'Число ставок на улице',
  n_callers: 'Число коллеров',
  n_players: 'Игроков за столом',
  n_flop: 'Игроков на флопе',
  n_active: 'Активных с фишками',
  time_ms: 'Тайминг (мс)',
  net_bb: 'Итог раздачи (bb)',
  ev_net_bb: 'EV олл-ина (bb)',
  ev_from_node_bb: 'EV от решения (bb)',
};

const FIELD_LABELS_EN: Record<string, string> = {
  eff_stack: 'Eff. stack (bb)',
  own_stack: 'Own stack (bb)',
  eff_stack_vpiped: 'Eff. stack VPIPed (bb)',
  pairwise_stack: 'Pairwise stack (bb)',
  starting_stack: 'Starting stack (bb)',
  pot_before_bb: 'Pot before action (bb)',
  street_initial_pot_bb: 'Street initial pot (bb)',
  spr: 'SPR',
  to_call_bb: 'To call (bb)',
  amount_bb: 'Action amount (bb)',
  effective_amount_bb: 'Effective bet (bb)',
  open_to_bb: 'Open raise (bb)',
  size_to_pot_pct: 'Size (% pot)',
  size_to_pot_bp: 'Size (pot bp)',
  raise_x: 'Raise multiple (×)',
  facing_bet_bb: 'Facing bet (bb)',
  n_bets: 'Bets on street',
  n_callers: 'Callers',
  n_players: 'Players at table',
  n_flop: 'Players on flop',
  n_active: 'Active with chips',
  time_ms: 'Timing (ms)',
  net_bb: 'Hand net (bb)',
  ev_net_bb: 'All-in EV (bb)',
  ev_from_node_bb: 'Decision EV (bb)',
};

function formatFieldComparison(expr: string, lang: 'ru' | 'en'): string {
  const m = expr.match(/^(\S+)\s+(>=|<=|>|<|==)\s+(.+)$/);
  if (!m) return expr;
  const [, field, op, val] = m;
  const opPretty = op === '>=' ? '≥' : op === '<=' ? '≤' : op;
  const dict = lang === 'en' ? FIELD_LABELS_EN : FIELD_LABELS_RU;
  return `${dict[field] ?? field} ${opPretty} ${val}`;
}

export const StatBuilderView: React.FC<StatBuilderViewProps> = ({
  subject,
  filter,
  catalog,
  numericFields,
  onOpenHand,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const fieldLabels = lang === 'en' ? FIELD_LABELS_EN : FIELD_LABELS_RU;
  const potTypesList = useMemo(
    () => [
      { id: 'Srp', label: 'SRP' },
      { id: 'Iso', label: tr('Изолейт', 'Isolate') },
      { id: '3bp', label: tr('3-бет пот', '3-Bet Pot') },
      { id: '4bp', label: tr('4-бет+ пот', '4-Bet+ Pot') },
      { id: 'Limp', label: tr('Лимп-пот', 'Limped Pot') },
    ],
    [tr]
  );
  const actionKindsList = useMemo(
    () => [
      { id: 'fold', label: tr('Пас', 'Fold'), cls: 'act-fold' },
      { id: 'check', label: tr('Чек', 'Check'), cls: 'act-check' },
      { id: 'call', label: tr('Колл', 'Call'), cls: 'act-call' },
      { id: 'bet', label: tr('Ставка', 'Bet'), cls: 'act-raise' },
      { id: 'raise', label: tr('Рейз', 'Raise'), cls: 'act-raise' },
      { id: 'allin', label: tr('Олл-ин', 'All-in'), cls: 'act-allin' },
    ],
    [tr]
  );
  const previewSeqRef = useRef(0);
  const [mode, setMode] = useState<'plain' | 'expression'>('plain');

  const [statName, setStatName] = useState(() => tr('Контбет флопа (тест)', 'Flop CBet (test)'));
  const [scope, setScope] = useState<PlainStatPreviewSpec['scope']>('Flop');
  const [positions, setPositions] = useState<string[]>([]);
  const [potTypes, setPotTypes] = useState<string[]>(['Srp']);
  const [ipMode, setIpMode] = useState<'any' | 'ip' | 'oop'>('any');
  const [isPfa, setIsPfa] = useState<'any' | 'yes' | 'no'>('yes');
  const [lineAnchor, setLineAnchor] = useState<PlainStatPreviewSpec['line_anchor']>('Suffix');
  const [crossStreet, setCrossStreet] = useState(false);
  const [visualSteps, setVisualSteps] = useState<VisualLineStep[]>([
    { actor: 'O1', action: 'x', street: 'flop' },
  ]);
  const [manualLineDsl, setManualLineDsl] = useState('');
  const [actionKinds, setActionKinds] = useState<string[]>(['bet']);
  const [sizingBasis, setSizingBasis] = useState<SizingBasis>('amount_to_pot');
  const [minSizePct, setMinSizePct] = useState('');
  const [maxSizePct, setMaxSizePct] = useState('');
  const [onlyAllin, setOnlyAllin] = useState(false);
  const [excludeAllin, setExcludeAllin] = useState(false);
  const [fieldComps, setFieldComps] = useState<string[]>([]);
  const [newCompField, setNewCompField] = useState(numericFields[0] || 'spr');
  const [newCompOp, setNewCompOp] = useState('>=');
  const [newCompVal, setNewCompVal] = useState('3.0');

  const [exprFormula, setExprFormula] = useState('Value(VPIP) - Value(PFR)');
  const [exprSearch, setExprSearch] = useState('');

  const [preview, setPreview] = useState<StatsPreviewResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const compiledLineDsl = useMemo(() => {
    if (manualLineDsl.trim()) return manualLineDsl.trim();
    if (visualSteps.length === 0) return '';
    return visualSteps
      .map((s) => `${crossStreet ? `${s.street}:` : ''}${s.actor}.${s.action}`)
      .join(' -> ');
  }, [manualLineDsl, visualSteps, crossStreet]);

  const toggleArr = (list: string[], val: string, setter: (v: string[]) => void) => {
    setter(list.includes(val) ? list.filter((x) => x !== val) : [...list, val]);
  };

  const runPreview = async () => {
    const seq = ++previewSeqRef.current;
    setLoading(true);
    setError(null);
    try {
      const mult =
        sizingBasis === 'amount_to_prev_action' || sizingBasis === 'in_bb' ? 10000 : 100;
      const minBp = minSizePct.trim() ? Math.round(Number(minSizePct.replace(',', '.')) * mult) : null;
      const maxBp = maxSizePct.trim() ? Math.round(Number(maxSizePct.replace(',', '.')) * mult) : null;

      const res = await api.previewStat({
        subject,
        filter,
        mode,
        plain:
          mode === 'plain'
            ? {
                id: 'CUSTOM_PREVIEW',
                scope,
                positions: positions.length ? positions : undefined,
                pot_types: potTypes.length ? potTypes : undefined,
                ip_mode: ipMode,
                line_dsl: compiledLineDsl || undefined,
                line_anchor: lineAnchor,
                cross_street: crossStreet,
                field_comparisons: fieldComps.length ? fieldComps : undefined,
                action_kinds: actionKinds.length ? actionKinds : undefined,
                sizing_basis: sizingBasis,
                min_size_bp: minBp != null && Number.isFinite(minBp) ? minBp : null,
                max_size_bp: maxBp != null && Number.isFinite(maxBp) ? maxBp : null,
                only_allin: onlyAllin,
                exclude_allin: excludeAllin,
                is_pfa: isPfa === 'any' ? null : isPfa === 'yes',
              }
            : null,
        expression:
          mode === 'expression'
            ? {
                id: 'CUSTOM_EXPR',
                formula: exprFormula,
              }
            : null,
        sample_limit: 10,
      });
      if (previewSeqRef.current !== seq) return;
      setPreview(res);
    } catch (err: unknown) {
      if (previewSeqRef.current !== seq) return;
      const msg = err instanceof Error ? err.message : tr('Ошибка расчёта стата', 'Failed to evaluate stat');
      setError(msg);
      onNotify('bad', msg);
    } finally {
      if (previewSeqRef.current === seq) setLoading(false);
    }
  };

  useEffect(() => {
    void runPreview();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [subject]);

  const filteredCatalog = useMemo(() => {
    const q = exprSearch.trim().toLowerCase();
    if (!q) return catalog.slice(0, 32);
    return catalog
      .filter(
        (c) =>
          c.id.toLowerCase().includes(q) ||
          c.group.toLowerCase().includes(q) ||
          c.description.toLowerCase().includes(q)
      )
      .slice(0, 32);
  }, [catalog, exprSearch]);

  const actionUids = preview?.action_hands.map((h) => h.hand_uid) ?? [];
  const missUids = preview?.miss_hands.map((h) => h.hand_uid) ?? [];

  return (
    <div className="view-pad">
      <div className="split-2-wide">
        {/* Left: Visual Line / Formula Builder (Zero Tech Jargon) */}
        <section className="pd-panel scroll-col">
          <div className="pd-panel-head">
            <h2 className="pd-panel-title">{tr('Конструктор статов', 'Stat Builder')}</h2>
            <div className="pd-seg" role="group">
              <button
                type="button"
                aria-pressed={mode === 'plain'}
                onClick={() => setMode('plain')}
              >
                {tr('Линия / Фильтр', 'Line / Filter')}
              </button>
              <button
                type="button"
                aria-pressed={mode === 'expression'}
                onClick={() => setMode('expression')}
              >
                {tr('Формула', 'Formula')}
              </button>
            </div>
          </div>

          <div className="scroll-body form-grid">
            <div className="form-row">
              <label>{tr('Название стата', 'Stat name')}</label>
              <input
                className="pd-input"
                value={statName}
                onChange={(e) => setStatName(e.target.value)}
              />
            </div>

            {mode === 'plain' ? (
              <>
                <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 1fr', gap: 8 }}>
                  <div className="form-row">
                    <label>{tr('Улица', 'Street')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Улица', 'Street')}
                      value={scope}
                      options={[
                        { value: 'Preflop', label: tr('Префлоп', 'Preflop') },
                        { value: 'Flop', label: tr('Флоп', 'Flop') },
                        { value: 'Turn', label: tr('Тёрн', 'Turn') },
                        { value: 'River', label: tr('Ривер', 'River') },
                        { value: 'AnyStreet', label: tr('Любая', 'Any') },
                      ]}
                      onChange={(val) => setScope(val as PlainStatPreviewSpec['scope'])}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Позиция', 'Position')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Позиция', 'Position')}
                      value={ipMode}
                      options={[
                        { value: 'any', label: tr('Любая', 'Any') },
                        { value: 'ip', label: tr('В позиции (IP)', 'In Position (IP)') },
                        { value: 'oop', label: tr('Без позиции (OOP)', 'Out of Position (OOP)') },
                      ]}
                      onChange={(val) => setIpMode(val as 'any' | 'ip' | 'oop')}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Агрессор префлопа', 'Preflop aggressor')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Агрессор префлопа', 'Preflop aggressor')}
                      value={isPfa}
                      options={[
                        { value: 'any', label: tr('Не важно', 'Any') },
                        { value: 'yes', label: tr('Да (PFA)', 'Yes (PFA)') },
                        { value: 'no', label: tr('Нет', 'No') },
                      ]}
                      onChange={(val) => setIsPfa(val as 'any' | 'yes' | 'no')}
                    />
                  </div>
                </div>

                <div className="form-row">
                  <label>{tr('Позиции игрока (пусто — все)', 'Player positions (empty = all)')}</label>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                    {ALL_POSITIONS.map((p) => (
                      <button
                        key={p}
                        type="button"
                        className="pd-chip"
                        aria-pressed={positions.includes(p)}
                        onClick={() => toggleArr(positions, p, setPositions)}
                      >
                        {p}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="form-row">
                  <label>{tr('Тип банка', 'Pot type')}</label>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                    {potTypesList.map((pt) => (
                      <button
                        key={pt.id}
                        type="button"
                        className="pd-chip"
                        aria-pressed={potTypes.includes(pt.id)}
                        onClick={() => toggleArr(potTypes, pt.id, setPotTypes)}
                      >
                        {pt.label}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="form-row">
                  <label>{tr('Целевое действие', 'Target action')}</label>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                    {actionKindsList.map((ak) => (
                      <button
                        key={ak.id}
                        type="button"
                        className={`pd-chip ${ak.cls}`}
                        aria-pressed={actionKinds.includes(ak.id)}
                        onClick={() => toggleArr(actionKinds, ak.id, setActionKinds)}
                      >
                        {ak.label}
                      </button>
                    ))}
                  </div>
                </div>

                {/* Visual Action Line Builder */}
                <div className="sb-street-card">
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                    <span style={{ fontSize: 13, fontWeight: 700 }}>{tr('Предшествующая линия', 'Preceding line')}</span>
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() =>
                        setVisualSteps((s) => [...s, { actor: 'O1', action: 'x', street: 'flop' }])
                      }
                    >
                      <Plus size={12} />
                      {tr('Шаг', 'Step')}
                    </button>
                  </div>

                  {visualSteps.map((step, i) => (
                    <div key={i} className="sb-step-row">
                      <PdSelect
                        size="xs"
                        fullWidth
                        ariaLabel={tr('Улица шага', 'Step street')}
                        value={step.street}
                        options={[
                          { value: 'pre', label: tr('Префлоп', 'Preflop') },
                          { value: 'flop', label: tr('Флоп', 'Flop') },
                          { value: 'turn', label: tr('Тёрн', 'Turn') },
                          { value: 'river', label: tr('Ривер', 'River') },
                        ]}
                        onChange={(val) =>
                          setVisualSteps((prev) =>
                            prev.map((x, idx) =>
                              idx === i ? { ...x, street: val as VisualLineStep['street'] } : x
                            )
                          )
                        }
                      />
                      <PdSelect
                        size="xs"
                        fullWidth
                        ariaLabel={tr('Участник шага', 'Step actor')}
                        value={step.actor}
                        options={[
                          { value: 'H', label: tr('Игрок', 'Hero') },
                          { value: 'O1', label: tr('Оппонент 1', 'Villain 1') },
                          { value: 'O2', label: tr('Оппонент 2', 'Villain 2') },
                          { value: 'ANY', label: tr('Любой', 'Any') },
                        ]}
                        onChange={(val) =>
                          setVisualSteps((prev) =>
                            prev.map((x, idx) =>
                              idx === i ? { ...x, actor: val as VisualLineStep['actor'] } : x
                            )
                          )
                        }
                      />
                      <PdSelect
                        size="xs"
                        fullWidth
                        ariaLabel={tr('Действие шага', 'Step action')}
                        value={step.action}
                        options={[
                          { value: 'x', label: tr('Чек', 'Check') },
                          { value: 'b', label: tr('Ставка', 'Bet') },
                          { value: 'c', label: tr('Колл', 'Call') },
                          { value: 'r', label: tr('Рейз', 'Raise') },
                          { value: 'f', label: tr('Пас', 'Fold') },
                          { value: 'a', label: tr('Олл-ин', 'All-in') },
                        ]}
                        onChange={(val) =>
                          setVisualSteps((prev) =>
                            prev.map((x, idx) =>
                              idx === i ? { ...x, action: val as VisualLineStep['action'] } : x
                            )
                          )
                        }
                      />
                      <button
                        type="button"
                        className="pd-btn xs ghost"
                        onClick={() => setVisualSteps((prev) => prev.filter((_, idx) => idx !== i))}
                        aria-label={tr('Удалить шаг', 'Remove step')}
                      >
                        <Trash2 size={12} />
                      </button>
                    </div>
                  ))}

                  <div className="form-inline">
                    <input
                      className="pd-input"
                      style={{ flex: '1 1 160px', height: 28, fontSize: 12 }}
                      value={manualLineDsl}
                      onChange={(e) => setManualLineDsl(e.target.value)}
                      placeholder={tr('Своя запись линии (необязательно)', 'Custom line DSL (optional)')}
                    />
                    <PdSelect
                      size="xs"
                      ariaLabel={tr('Привязка линии', 'Line anchor')}
                      value={lineAnchor ?? 'Suffix'}
                      options={[
                        { value: 'Suffix', label: tr('В конце улицы', 'End of street') },
                        { value: 'Prefix', label: tr('В начале улицы', 'Start of street') },
                        { value: 'Exact', label: tr('Точное совпадение', 'Exact match') },
                        { value: 'Subsequence', label: tr('Любой отрезок', 'Subsequence') },
                      ]}
                      onChange={(val) => setLineAnchor(val as PlainStatPreviewSpec['line_anchor'])}
                    />
                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, color: 'var(--dim)' }}>
                      <input
                        type="checkbox"
                        checked={crossStreet}
                        onChange={(e) => setCrossStreet(e.target.checked)}
                      />
                      {tr('Сквозная по улицам', 'Cross-street')}
                    </label>
                  </div>
                </div>

                {/* Sizing & All-in bounds */}
                <div style={{ display: 'grid', gridTemplateColumns: '1.3fr 1fr 1fr', gap: 8 }}>
                  <div className="form-row">
                    <label>{tr('Базис сайзинга', 'Sizing basis')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Базис сайзинга', 'Sizing basis')}
                      value={sizingBasis}
                      options={[
                        { value: 'amount_to_pot', label: tr('% банка', '% pot') },
                        { value: 'amount_to_initial_pot', label: tr('% нач. банка', '% init pot') },
                        { value: 'amount_to_prev_action', label: tr('× пред. ставка', '× prev bet') },
                        { value: 'in_bb', label: 'bb' },
                        { value: 'pl_pot_pct', label: tr('PL % банка', 'PL % pot') },
                      ]}
                      onChange={(val) => setSizingBasis(val as SizingBasis)}
                    />
                  </div>
                  <div className="form-row">
                    <label>
                      {tr('От', 'Min')} ({sizingBasis === 'in_bb' ? 'bb' : sizingBasis === 'amount_to_prev_action' ? '×' : '%'})
                    </label>
                    <input
                      className="pd-input"
                      type="number"
                      step={sizingBasis === 'amount_to_prev_action' || sizingBasis === 'in_bb' ? '0.1' : '1'}
                      value={minSizePct}
                      onChange={(e) => setMinSizePct(e.target.value)}
                      placeholder={sizingBasis === 'amount_to_prev_action' ? '2.2' : sizingBasis === 'in_bb' ? '2.5' : '25'}
                    />
                  </div>
                  <div className="form-row">
                    <label>
                      {tr('До', 'Max')} ({sizingBasis === 'in_bb' ? 'bb' : sizingBasis === 'amount_to_prev_action' ? '×' : '%'})
                    </label>
                    <input
                      className="pd-input"
                      type="number"
                      step={sizingBasis === 'amount_to_prev_action' || sizingBasis === 'in_bb' ? '0.1' : '1'}
                      value={maxSizePct}
                      onChange={(e) => setMaxSizePct(e.target.value)}
                      placeholder={sizingBasis === 'amount_to_prev_action' ? '3.5' : sizingBasis === 'in_bb' ? '6.0' : '75'}
                    />
                  </div>
                </div>

                <div className="form-inline" style={{ fontSize: 12.5, color: 'var(--dim)' }}>
                  <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                    <input
                      type="checkbox"
                      checked={onlyAllin}
                      onChange={(e) => {
                        setOnlyAllin(e.target.checked);
                        if (e.target.checked) setExcludeAllin(false);
                      }}
                    />
                    {tr('Только олл-ин', 'All-in only')}
                  </label>
                  <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                    <input
                      type="checkbox"
                      checked={excludeAllin}
                      onChange={(e) => {
                        setExcludeAllin(e.target.checked);
                        if (e.target.checked) setOnlyAllin(false);
                      }}
                    />
                    {tr('Исключить олл-ин', 'Exclude all-in')}
                  </label>
                </div>

                {/* Numeric parameter comparisons */}
                <div className="sb-street-card">
                  <span style={{ fontSize: 13, fontWeight: 700 }}>{tr('Условия по стеку, SPR и банку', 'Stack, SPR & pot conditions')}</span>
                  <div className="form-inline">
                    <PdSelect
                      size="xs"
                      ariaLabel={tr('Параметр условия', 'Condition field')}
                      style={{ flex: '1 1 140px' }}
                      value={newCompField}
                      options={(numericFields.length
                        ? numericFields
                        : ['eff_stack', 'own_stack', 'spr', 'pot_before_bb']
                      ).map((f) => ({
                        value: f,
                        label: fieldLabels[f] ?? f,
                      }))}
                      onChange={(val) => setNewCompField(val)}
                    />
                    <PdSelect
                      size="xs"
                      ariaLabel={tr('Оператор сравнения', 'Comparison operator')}
                      style={{ width: 54, flex: 'none' }}
                      value={newCompOp}
                      options={[
                        { value: '>=', label: '≥' },
                        { value: '<=', label: '≤' },
                        { value: '>', label: '>' },
                        { value: '<', label: '<' },
                      ]}
                      onChange={(val) => setNewCompOp(val)}
                    />
                    <input
                      className="pd-input"
                      style={{ width: 68, height: 28, fontSize: 12 }}
                      value={newCompVal}
                      onChange={(e) => setNewCompVal(e.target.value)}
                    />
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() => {
                        const expr = `${newCompField} ${newCompOp} ${newCompVal}`.trim();
                        if (expr && !fieldComps.includes(expr)) {
                          setFieldComps((prev) => [...prev, expr]);
                        }
                      }}
                    >
                      <Plus size={12} />
                      {tr('Добавить', 'Add')}
                    </button>
                  </div>
                  {fieldComps.length > 0 ? (
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 5 }}>
                      {fieldComps.map((c) => (
                        <button
                          key={c}
                          type="button"
                          className="pd-badge gold"
                          onClick={() => setFieldComps((prev) => prev.filter((x) => x !== c))}
                          title={tr('Нажмите чтобы удалить', 'Click to remove')}
                        >
                          {formatFieldComparison(c, lang)} ×
                        </button>
                      ))}
                    </div>
                  ) : null}
                </div>
              </>
            ) : (
              <>
                <div className="form-row">
                  <label>{tr('Формула расчёта (Value / Cases / Opps / EVFromNodeBB)', 'Formula (Value / Cases / Opps / EVFromNodeBB)')}</label>
                  <textarea
                    className="pd-textarea mono"
                    rows={4}
                    value={exprFormula}
                    onChange={(e) => setExprFormula(e.target.value)}
                    placeholder="Value(VPIP) - Value(PFR)"
                  />
                </div>
                <div className="form-row">
                  <label>{tr(`Вставить встроенный стат (${catalog.length})`, `Insert built-in stat (${catalog.length})`)}</label>
                  <input
                    className="pd-input"
                    value={exprSearch}
                    onChange={(e) => setExprSearch(e.target.value)}
                    placeholder={tr('Поиск стата (CBET, 3BET, WTSD...)', 'Search stat (CBET, 3BET, WTSD...)')}
                  />
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 4 }}>
                    {filteredCatalog.map((s) => (
                      <button
                        key={s.id}
                        type="button"
                        className="pd-chip"
                        title={s.description}
                        onClick={() => setExprFormula((f) => `${f}${f.trim() ? ' + ' : ''}Value(${s.id})`)}
                      >
                        {s.id}
                      </button>
                    ))}
                  </div>
                </div>
              </>
            )}

            <button
              type="button"
              className="pd-btn gold"
              disabled={loading}
              onClick={() => void runPreview()}
            >
              <Play size={14} />
              {loading ? tr('Пересчёт...', 'Evaluating...') : tr('Проверить на базе', 'Preview on DB')}
            </button>
          </div>
        </section>

        {/* Right: Instant Preview + 10 Action & 10 Miss Hands */}
        <section className="pd-panel scroll-col">
          <div className="pd-panel-head">
            <h2 className="pd-panel-title">{tr('Предпросмотр результата', 'Live Preview')}</h2>
            {preview ? (
              <span className="dim" style={{ fontSize: 12 }}>
                {tr(`Расчёт за ${preview.eval_ms.toFixed(1)} мс`, `Evaluated in ${preview.eval_ms.toFixed(1)} ms`)}
              </span>
            ) : null}
          </div>

          <div className="scroll-body" style={{ display: 'grid', alignContent: 'start', gap: 12 }}>
            {error ? (
              <div style={{ color: 'var(--a-allin)', fontSize: 13 }}>{error}</div>
            ) : null}

            <div className="stat-summary-grid">
              <div className="stat-card">
                <small>{tr('Частота', 'Frequency')}</small>
                <b style={{ color: preview?.stat.no_data ? 'var(--faint)' : 'var(--accent)' }}>
                  {preview ? preview.stat.display : '--'}
                </b>
                <span>{statName}</span>
              </div>
              <div className="stat-card">
                <small>{tr('Действия / Шансы', 'Actions / Opps')}</small>
                <b>
                  {preview
                    ? `${fmtInt(preview.stat.actions)} / ${fmtInt(preview.stat.opps)}`
                    : '--'}
                </b>
                <span>
                  {tr('Сделано:', 'Action:')} {fmtInt(preview?.action_total)} · {tr('Пропуск:', 'Miss:')} {fmtInt(preview?.miss_total)}
                </span>
              </div>
              <div className="stat-card">
                <small>{tr('EV от решения', 'Decision EV')}</small>
                <b
                  style={{
                    color:
                      preview?.stat.ev_from_node_bb_per_action == null
                        ? 'var(--faint)'
                        : preview.stat.ev_from_node_bb_per_action >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtSignedBb(preview?.stat.ev_from_node_bb_per_action, 2)}
                </b>
                <span>{tr('Сумма:', 'Total:')} {fmtSignedBb(preview?.stat.ev_from_node_bb_total, 1)}</span>
              </div>
              <div className="stat-card">
                <small>{tr('Факт от решения', 'Decision Net')}</small>
                <b
                  style={{
                    color:
                      preview?.stat.net_from_node_bb_per_action == null
                        ? 'var(--faint)'
                        : preview.stat.net_from_node_bb_per_action >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtSignedBb(preview?.stat.net_from_node_bb_per_action, 2)}
                </b>
                <span>{tr('Сумма:', 'Total:')} {fmtSignedBb(preview?.stat.net_from_node_bb_total, 1)}</span>
              </div>
            </div>

            <div className="sb-preview-split">
              <div className="ins-section" style={{ borderTop: 0, paddingTop: 4 }}>
                <div className="ins-sec-head">
                  <span className="ins-sec-title" style={{ color: 'var(--hero)' }}>
                    {tr('Действие', 'Action')} ({fmtInt(preview?.action_total ?? 0)})
                  </span>
                  <span className="faint" style={{ fontSize: 11.5 }}>{tr('до 10 примеров', 'up to 10 hands')}</span>
                </div>
                {preview && preview.action_hands.length > 0 ? (
                  <div className="hlist">
                    {preview.action_hands.map((h) => (
                      <button
                        key={`a-${h.hand_uid}-${h.player_id}`}
                        type="button"
                        className="hlist-row"
                        onClick={() => onOpenHand(h.hand_uid, actionUids, undefined, h.player_id)}
                      >
                        <CardRow cards={h.hole_cards} width={21} flat tight emptyPlaceholder />
                        <div className="hlist-meta">
                          <b>
                            <span className="dim">{h.position}</span>{' '}
                            <span style={{ color: actionColor(h.action || '') }}>
                              {actionLabelRu(h.action || '', lang)}
                            </span>
                            {h.sizing_bp != null ? ` ${fmtRatioBp(h.sizing_bp, sizingBasis)}` : ''}
                          </b>
                          <small>#{h.hand_uid} · {h.player_name}</small>
                        </div>
                        <CardRow cards={h.board_cards.slice(0, 5)} width={17} flat tight />
                        <span
                          className="hlist-net"
                          style={{ color: h.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                        >
                          {fmtSignedBb(h.net_bb, 1)}
                        </span>
                      </button>
                    ))}
                  </div>
                ) : (
                  <div className="pd-empty" style={{ padding: 14 }}>{tr('Нет раздач', 'No hands')}</div>
                )}
              </div>

              <div className="ins-section" style={{ borderTop: 0, paddingTop: 4 }}>
                <div className="ins-sec-head">
                  <span className="ins-sec-title" style={{ color: 'var(--a-fold)' }}>
                    {tr('Пропуск', 'Miss')} ({fmtInt(preview?.miss_total ?? 0)})
                  </span>
                  <span className="faint" style={{ fontSize: 11.5 }}>{tr('до 10 примеров', 'up to 10 hands')}</span>
                </div>
                {preview && preview.miss_hands.length > 0 ? (
                  <div className="hlist">
                    {preview.miss_hands.map((h) => (
                      <button
                        key={`m-${h.hand_uid}-${h.player_id}`}
                        type="button"
                        className="hlist-row"
                        onClick={() => onOpenHand(h.hand_uid, missUids, undefined, h.player_id)}
                      >
                        <CardRow cards={h.hole_cards} width={21} flat tight emptyPlaceholder />
                        <div className="hlist-meta">
                          <b>
                            <span className="dim">{h.position}</span>{' '}
                            <span style={{ color: actionColor(h.action || '') }}>
                              {actionLabelRu(h.action || '', lang)}
                            </span>
                          </b>
                          <small>#{h.hand_uid} · {h.player_name}</small>
                        </div>
                        <CardRow cards={h.board_cards.slice(0, 5)} width={17} flat tight />
                        <span
                          className="hlist-net"
                          style={{ color: h.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                        >
                          {fmtSignedBb(h.net_bb, 1)}
                        </span>
                      </button>
                    ))}
                  </div>
                ) : (
                  <div className="pd-empty" style={{ padding: 14 }}>{tr('Нет раздач', 'No hands')}</div>
                )}
              </div>
            </div>
          </div>
        </section>
      </div>
    </div>
  );
};
