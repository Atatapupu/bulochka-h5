import React from 'react';
import type { SizingBasis, SizingHistogramDto } from '../api/types';
import { fmtInt, fmtPct, fmtRatioBp, fmtSigned, fmtSignedBb } from '../utils/format';
import { PdSelect } from './PdSelect';

interface SizingHistogramProps {
  histograms: SizingHistogramDto[];
  basis: SizingBasis;
  onBasisChange: (b: SizingBasis) => void;
  selectedBucket: number | null;
  onSelectBucket: (bucketIndex: number | null) => void;
}

const PRIMARY_BASES: Array<{ id: SizingBasis; label: string }> = [
  { id: 'amount_to_pot', label: '% банка' },
  { id: 'in_bb', label: 'bb' },
];

const EXTRA_BASES: Array<{ id: SizingBasis; label: string }> = [
  { id: 'amount_to_initial_pot', label: '% нач. банка' },
  { id: 'amount_to_prev_action', label: '× пред. ставка' },
  { id: 'pl_pot_pct', label: 'PL % банка' },
];

function compactBucketLabel(raw: string, basis: SizingBasis, isDense: boolean): string {
  const dashed = raw.replace(/-/g, '–');
  if (!isDense) return dashed;
  if (basis === 'amount_to_pot' || basis === 'amount_to_initial_pot' || basis === 'pl_pot_pct') {
    return dashed.replace(/%/g, '');
  }
  return dashed.replace(/\s*bb$/i, '');
}

function fmtBucketShare(count: number, share: number | null | undefined): string {
  if (count <= 0) return '--';
  if (share == null || !Number.isFinite(share)) return '--';
  if (share > 0 && share < 0.5) return '<1%';
  return `${Math.round(share)}%`;
}

export const SizingHistogram: React.FC<SizingHistogramProps> = ({
  histograms,
  basis,
  onBasisChange,
  selectedBucket,
  onSelectBucket,
}) => {
  const active = histograms.find((h) => h.basis === basis) ?? histograms[0] ?? null;
  const maxCount = active ? Math.max(1, ...active.buckets.map((b) => b.count)) : 1;
  const isExtraActive = EXTRA_BASES.some((b) => b.id === basis);

  return (
    <div className="ins-section">
      <div className="ins-sec-head">
        <span className="ins-sec-title">Распределение сайзингов</span>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
          <div className="pd-seg" role="group" aria-label="Основной базис сайзинга">
            {PRIMARY_BASES.map((tab) => {
              const exists = histograms.some((h) => h.basis === tab.id);
              return (
                <button
                  key={tab.id}
                  type="button"
                  aria-pressed={basis === tab.id}
                  disabled={!exists && histograms.length > 0}
                  onClick={() => {
                    onSelectBucket(null);
                    onBasisChange(tab.id);
                  }}
                >
                  {tab.label}
                </button>
              );
            })}
          </div>
          <PdSelect
            size="xs"
            ariaLabel="Другие базисы сайзинга"
            placeholder="Ещё"
            style={{ width: isExtraActive ? 116 : 64 }}
            value={isExtraActive ? basis : ''}
            options={EXTRA_BASES.map((b) => ({ value: b.id, label: b.label }))}
            onChange={(val) => {
              if (!val) return;
              onSelectBucket(null);
              onBasisChange(val as SizingBasis);
            }}
          />
        </div>
      </div>

      {!active || active.total_sized_actions === 0 ? (
        <div className="pd-empty" style={{ padding: '14px 8px' }}>
          Нет сайзинговых действий для выбранного стата (--).
        </div>
      ) : (
        <>
          <div style={{ display: 'flex', flexWrap: 'wrap', gap: '8px 14px', fontSize: 12, color: 'var(--dim)' }}>
            <span>
              Ставок: <b style={{ color: 'var(--text)' }}>{fmtInt(active.total_sized_actions)}</b>
            </span>
            <span>
              Средний:{' '}
              <b style={{ color: 'var(--text)' }}>{fmtRatioBp(active.mean_size_bp, active.basis)}</b>
            </span>
            <span>
              Диапазон:{' '}
              <b style={{ color: 'var(--text)' }}>
                {fmtRatioBp(active.min_size_bp, active.basis)}..{fmtRatioBp(active.max_size_bp, active.basis)}
              </b>
            </span>
            {active.allin_count > 0 ? (
              <span>
                Олл-ин: <b style={{ color: 'var(--a-allin)' }}>{fmtInt(active.allin_count)}</b>
              </span>
            ) : null}
            {active.buckets.length >= 8 ? (
              <span className="faint" style={{ marginLeft: selectedBucket != null ? 0 : 'auto' }}>
                EV в bb
              </span>
            ) : null}
            {selectedBucket != null ? (
              <button
                type="button"
                className="pd-btn xs ghost"
                style={{ marginLeft: 'auto', color: 'var(--accent)' }}
                onClick={() => onSelectBucket(null)}
              >
                Сбросить интервал
              </button>
            ) : null}
          </div>

          <div className="hist-scroll">
            <div
              className="hist-bars"
              style={
                {
                  '--hist-cols': Math.max(1, active.buckets.length),
                } as React.CSSProperties
              }
            >
              {active.buckets.map((b) => {
                const dense = active.buckets.length >= 8;
                const heightPct = b.count > 0 ? Math.max(5, Math.round((b.count / maxCount) * 100)) : 0;
                const isSelected = selectedBucket === b.index;
                const evMean = b.ev_from_node_bb_mean;
                return (
                  <button
                    key={b.index}
                    type="button"
                    className={`hist-col ${isSelected ? 'active' : ''}`}
                    onClick={() => onSelectBucket(isSelected ? null : b.index)}
                    title={`${b.label} · n=${b.count} · Доля=${fmtPct(b.share_of_street)} · EV=${fmtSignedBb(evMean)}`}
                  >
                    <span className="hist-pct">
                      {fmtBucketShare(b.count, b.share_of_street)}
                    </span>
                    <span className="hist-n">
                      {b.count > 0 ? fmtInt(b.count) : ''}
                    </span>
                    <div className="hist-track">
                      <div
                        className="hist-fill"
                        style={{
                          height: `${heightPct}%`,
                          opacity: b.count > 0 ? 1 : 0,
                        }}
                      />
                    </div>
                    <span className="hist-label">
                      {compactBucketLabel(b.label, active.basis, dense)}
                    </span>
                    <span
                      className="hist-ev"
                      style={{
                        color:
                          evMean == null
                            ? 'var(--faint)'
                            : evMean >= 0
                              ? 'var(--hero)'
                              : 'var(--a-allin)',
                      }}
                    >
                      {evMean != null
                        ? dense
                          ? fmtSigned(evMean, 1)
                          : fmtSignedBb(evMean, 1)
                        : '--'}
                    </span>
                  </button>
                );
              })}
            </div>
          </div>
        </>
      )}
    </div>
  );
};
