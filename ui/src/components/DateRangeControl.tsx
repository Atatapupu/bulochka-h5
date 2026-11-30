import React, { useEffect, useState } from 'react';
import { useI18n } from '../i18n';
import {
  type DateRangeSpec,
  EMPTY_DATE_RANGE,
  isDateRangeActive,
  type RollingUnit,
} from '../utils/uiPrefs';

interface DateRangeControlProps {
  value: DateRangeSpec;
  onChange: (next: DateRangeSpec) => void;
  label?: string;
  compact?: boolean;
}

const ROLLING_PRESETS: Array<{ amount: number; unit: RollingUnit; ru: string; en: string }> = [
  { amount: 24, unit: 'hours', ru: '24ч', en: '24h' },
  { amount: 2, unit: 'days', ru: '2д', en: '2d' },
  { amount: 7, unit: 'days', ru: '7д', en: '7d' },
  { amount: 30, unit: 'days', ru: '30д', en: '30d' },
];

export const DateRangeControl: React.FC<DateRangeControlProps> = ({
  value,
  onChange,
  label,
  compact = false,
}) => {
  const { tr } = useI18n();
  const [customAmount, setCustomAmount] = useState<string>(() =>
    value.mode === 'rolling' ? String(value.amount) : ''
  );
  const [customUnit, setCustomUnit] = useState<RollingUnit>(() =>
    value.mode === 'rolling' ? value.unit : 'days'
  );

  useEffect(() => {
    if (value.mode === 'rolling') {
      setCustomAmount(String(value.amount));
      setCustomUnit(value.unit);
    } else if (value.mode === 'all') {
      setCustomAmount('');
    }
  }, [value]);

  const active = isDateRangeActive(value);

  const applyCustomRolling = (rawAmt: string, unit: RollingUnit) => {
    const cleaned = rawAmt.replace(/[^\d]/g, '').slice(0, 4);
    setCustomAmount(cleaned);
    setCustomUnit(unit);
    if (!cleaned) {
      if (value.mode === 'rolling') onChange(EMPTY_DATE_RANGE);
      return;
    }
    const n = Number(cleaned);
    if (Number.isFinite(n) && n >= 1) {
      onChange({ mode: 'rolling', amount: Math.min(9999, Math.floor(n)), unit });
    }
  };

  const fromVal = value.mode === 'range' ? value.from : '';
  const toVal = value.mode === 'range' ? value.to : '';

  return (
    <div className={`pd-daterange ${compact ? 'compact' : ''}`}>
      <div className="pd-daterange-head">
        {label ? <label>{label}</label> : null}
        <div className="pd-daterange-presets" role="group" aria-label={tr('Быстрый период', 'Quick date range')}>
          {ROLLING_PRESETS.map((p) => {
            const isSel =
              value.mode === 'rolling' && value.amount === p.amount && value.unit === p.unit;
            return (
              <button
                key={`${p.amount}_${p.unit}`}
                type="button"
                className={`pd-btn xs ${isSel ? 'active' : ''}`}
                aria-pressed={isSel}
                onClick={() =>
                  onChange(isSel ? EMPTY_DATE_RANGE : { mode: 'rolling', amount: p.amount, unit: p.unit })
                }
              >
                {tr(p.ru, p.en)}
              </button>
            );
          })}
          {active ? (
            <button
              type="button"
              className="pd-btn xs ghost"
              onClick={() => onChange(EMPTY_DATE_RANGE)}
            >
              {tr('Все', 'All')}
            </button>
          ) : null}
        </div>
      </div>

      <div className="pd-daterange-rolling">
        <span className="pd-daterange-prefix">{tr('Последние', 'Last')}</span>
        <input
          type="number"
          inputMode="numeric"
          min={1}
          max={9999}
          className="pd-input pd-daterange-num"
          placeholder="X"
          aria-label={tr('Количество последних часов или дней', 'Last N hours or days')}
          value={customAmount}
          onChange={(e) => applyCustomRolling(e.target.value, customUnit)}
        />
        <div className="pd-seg pd-daterange-unit" role="group" aria-label={tr('Единица периода', 'Time unit')}>
          <button
            type="button"
            aria-pressed={customUnit === 'hours'}
            onClick={() => {
              const nextAmt = customAmount || '24';
              applyCustomRolling(nextAmt, 'hours');
            }}
          >
            {tr('ч', 'h')}
          </button>
          <button
            type="button"
            aria-pressed={customUnit === 'days'}
            onClick={() => {
              const nextAmt = customAmount || '2';
              applyCustomRolling(nextAmt, 'days');
            }}
          >
            {tr('дн', 'd')}
          </button>
        </div>
      </div>

      <div className="pd-filter-grid">
        <input
          type="date"
          className="pd-input"
          aria-label={tr('Дата от', 'Date from')}
          value={fromVal}
          onChange={(e) => {
            const nextFrom = e.target.value;
            if (!nextFrom && !toVal) {
              onChange(EMPTY_DATE_RANGE);
            } else {
              onChange({ mode: 'range', from: nextFrom, to: toVal });
            }
          }}
        />
        <input
          type="date"
          className="pd-input"
          aria-label={tr('Дата до', 'Date to')}
          value={toVal}
          onChange={(e) => {
            const nextTo = e.target.value;
            if (!fromVal && !nextTo) {
              onChange(EMPTY_DATE_RANGE);
            } else {
              onChange({ mode: 'range', from: fromVal, to: nextTo });
            }
          }}
        />
      </div>
    </div>
  );
};
