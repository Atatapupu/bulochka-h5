import React from 'react';
import type { PostflopCategoriesDto, PostflopCategory } from '../api/types';
import { fmtInt, fmtPct, fmtSignedBb } from '../utils/format';

interface StrengthCategoriesProps {
  data: PostflopCategoriesDto;
  handSet?: 'action' | 'miss' | 'opportunity';
  selectedCategory: PostflopCategory | null;
  onSelectCategory: (cat: PostflopCategory | null) => void;
}

const ORDERED_CATS: Array<{ id: PostflopCategory; ru: string }> = [
  { id: 'monster', ru: 'Монстр' },
  { id: 'strong', ru: 'Сильная' },
  { id: 'medium', ru: 'Средняя' },
  { id: 'weak', ru: 'Слабая' },
  { id: 'draw', ru: 'Дро' },
  { id: 'air', ru: 'Воздух' },
];

export const StrengthCategories: React.FC<StrengthCategoriesProps> = ({
  data,
  handSet = 'action',
  selectedCategory,
  onSelectCategory,
}) => {
  const byCat = new Map(data.categories.map((c) => [c.category, c]));
  const total = Math.max(1, data.classified_count);

  return (
    <div className="ins-section">
      <div className="ins-sec-head">
        <span className="ins-sec-title">
          Сила руки на постфлопе{' '}
          <span className="dim" style={{ fontWeight: 500 }}>
            ({fmtInt(data.classified_count)})
          </span>
        </span>
        {selectedCategory ? (
          <button
            type="button"
            className="pd-btn xs ghost"
            style={{ color: 'var(--accent)' }}
            onClick={() => onSelectCategory(null)}
          >
            Сбросить
          </button>
        ) : null}
      </div>

      {/* Explicit Russian action-color legend so every segment is clear */}
      <div className="matrix-legend">
        <span><i className="bg-allin" />Олл-ин</span>
        <span><i className="bg-raise" />Ставка / Рейз</span>
        <span><i className="bg-call" />Колл</span>
        <span><i className="bg-check" />Чек</span>
        <span><i className="bg-fold" />Пас</span>
      </div>

      {data.classified_count === 0 ? (
        <div className="pd-empty" style={{ padding: '12px 6px' }}>
          Постфлоп-классификация недоступна для этой выборки (--).
        </div>
      ) : (
        <div className="str-list">
          {ORDERED_CATS.map(({ id, ru }) => {
            const row = byCat.get(id);
            const cnt = row?.count ?? 0;
            const share = data.classified_count > 0 ? (cnt / total) * 100 : null;
            const totAct = row
              ? row.fold + row.check + row.call + row.bet_raise + row.allin
              : 0;
            const isSelected = selectedCategory === id;

            return (
              <button
                key={id}
                type="button"
                className={`str-row ${isSelected ? 'active' : ''}`}
                onClick={() => onSelectCategory(isSelected ? null : id)}
                title={
                  row
                    ? `${ru}: n=${row.count} (${fmtPct(share)}), Действие=${fmtPct(row.action_pct)}, EV=${fmtSignedBb(
                        handSet === 'action'
                          ? (row.action_ev_bb_mean ?? row.ev_bb_mean)
                          : handSet === 'miss'
                            ? (row.miss_ev_bb_mean ?? row.ev_bb_mean)
                            : row.ev_bb_mean
                      )} · Олл-ин:${row.allin} Ставка/Рейз:${row.bet_raise} Колл:${row.call} Чек:${row.check} Пас:${row.fold}`
                    : `${ru}: --`
                }
              >
                <span className="str-name">{ru}</span>
                <div className="str-bar" aria-hidden="true">
                  {row && totAct > 0 ? (
                    <>
                      {row.allin > 0 && (
                        <span className="bg-allin" style={{ width: `${(row.allin / totAct) * 100}%` }} />
                      )}
                      {row.bet_raise > 0 && (
                        <span className="bg-raise" style={{ width: `${(row.bet_raise / totAct) * 100}%` }} />
                      )}
                      {row.call > 0 && (
                        <span className="bg-call" style={{ width: `${(row.call / totAct) * 100}%` }} />
                      )}
                      {row.check > 0 && (
                        <span className="bg-check" style={{ width: `${(row.check / totAct) * 100}%` }} />
                      )}
                      {row.fold > 0 && (
                        <span className="bg-fold" style={{ width: `${(row.fold / totAct) * 100}%` }} />
                      )}
                    </>
                  ) : null}
                </div>
                <span className="str-share num">{cnt > 0 ? fmtPct(share, 0) : '--'}</span>
                <span className="str-n num">n={fmtInt(cnt)}</span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
};
