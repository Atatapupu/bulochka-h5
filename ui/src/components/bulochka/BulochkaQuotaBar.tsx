import React, { useEffect, useRef, useState } from 'react';
import { AlertTriangle, ExternalLink } from 'lucide-react';
import { useI18n } from '../../i18n';
import { fmtInt } from '../../utils/format';
import {
  type BulochkaTopupTab,
  openBulochkaTopup,
  sanitizeHandLimitInput,
} from './bulochkaModels';

export interface BulochkaLimitBarProps {
  label: string;
  presets: readonly number[];
  allowAll?: boolean;
  allLabel?: string;
  value: number | null;
  onChange: (next: number | null) => void;
  balanceCap?: number | null;
  maxValue?: number;
  disabled?: boolean;
  rightMeta?: React.ReactNode;
}

export const BulochkaLimitBar: React.FC<BulochkaLimitBarProps> = ({
  label,
  presets,
  allowAll = true,
  allLabel,
  value,
  onChange,
  balanceCap = null,
  maxValue = 200_000,
  disabled = false,
  rightMeta,
}) => {
  const { tr } = useI18n();
  const [inputText, setInputText] = useState<string>(value != null ? String(value) : '');
  const timerRef = useRef<number | null>(null);
  const lastCommittedRef = useRef<number | null>(value);

  useEffect(() => {
    lastCommittedRef.current = value;
    setInputText(value != null ? String(value) : '');
  }, [value]);

  useEffect(() => {
    return () => {
      if (timerRef.current != null) window.clearTimeout(timerRef.current);
    };
  }, []);

  const commitImmediate = (next: number | null) => {
    if (timerRef.current != null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    if (lastCommittedRef.current === next && inputText === (next != null ? String(next) : '')) {
      return;
    }
    lastCommittedRef.current = next;
    setInputText(next != null ? String(next) : '');
    onChange(next);
  };

  const handleInputChange = (raw: string) => {
    setInputText(raw);
    if (timerRef.current != null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    const trimmed = raw.trim();
    if (!trimmed) {
      if (allowAll) {
        timerRef.current = window.setTimeout(() => {
          lastCommittedRef.current = null;
          onChange(null);
        }, 160);
      }
      return;
    }
    const parsed = sanitizeHandLimitInput(trimmed, maxValue);
    if (parsed == null) return;
    timerRef.current = window.setTimeout(() => {
      if (lastCommittedRef.current !== parsed) {
        lastCommittedRef.current = parsed;
        onChange(parsed);
      }
    }, 160);
  };

  const flushInput = () => {
    if (timerRef.current != null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    const trimmed = inputText.trim();
    if (!trimmed) {
      if (allowAll) {
        if (lastCommittedRef.current !== null) {
          lastCommittedRef.current = null;
          onChange(null);
        }
      } else {
        setInputText(value != null ? String(value) : '');
      }
      return;
    }
    const parsed = sanitizeHandLimitInput(trimmed, maxValue);
    if (parsed == null) {
      setInputText(value != null ? String(value) : '');
      return;
    }
    setInputText(String(parsed));
    if (lastCommittedRef.current !== parsed) {
      lastCommittedRef.current = parsed;
      onChange(parsed);
    }
  };

  const showBalanceBtn =
    balanceCap != null &&
    balanceCap > 0 &&
    balanceCap <= maxValue;

  return (
    <div className="bul-limit-box">
      <div className="bul-limit-head">
        <span>{label}</span>
        {rightMeta ? <span className="faint">{rightMeta}</span> : null}
      </div>
      <div className="bul-limit-controls">
        <div className="pd-seg sm">
          {presets.map((n) => (
            <button
              key={n}
              type="button"
              aria-pressed={value === n}
              disabled={disabled}
              onClick={() => commitImmediate(n)}
            >
              {fmtInt(n)}
            </button>
          ))}
          {showBalanceBtn ? (
            <button
              type="button"
              aria-pressed={value === balanceCap}
              disabled={disabled}
              onClick={() => commitImmediate(balanceCap!)}
              title={tr('Выбрать ровно столько, сколько доступно на балансе', 'Fit exact available balance')}
            >
              {tr(`По балансу (${fmtInt(balanceCap!)})`, `Max balance (${fmtInt(balanceCap!)})`)}
            </button>
          ) : null}
          {allowAll ? (
            <button
              type="button"
              aria-pressed={value === null}
              disabled={disabled}
              onClick={() => commitImmediate(null)}
            >
              {allLabel || tr('Все', 'All')}
            </button>
          ) : null}
        </div>
        <input
          type="number"
          min={1}
          max={maxValue}
          step={1}
          inputMode="numeric"
          className="pd-input bul-limit-input num"
          disabled={disabled}
          value={inputText}
          onChange={(e) => handleInputChange(e.target.value)}
          onBlur={flushInput}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              flushInput();
            }
          }}
          placeholder={tr('Точное число', 'Exact count')}
          aria-label={label}
        />
      </div>
    </div>
  );
};

export interface BulochkaQuotaNoticeProps {
  available: number | null;
  cost: number;
  unitWord?: string;
  fitCap?: number | null;
  topupTab: BulochkaTopupTab;
  onFitToBalance?: () => void;
  extraLeft?: React.ReactNode;
}

export const BulochkaQuotaNotice: React.FC<BulochkaQuotaNoticeProps> = ({
  available,
  cost,
  unitWord,
  fitCap = null,
  topupTab,
  onFitToBalance,
  extraLeft,
}) => {
  const { tr } = useI18n();
  const unit = unitWord ?? tr('рук', 'hands');
  const zeroBalance = available != null && available <= 0;
  const overQuota = available != null && cost > available;
  const remaining = available != null ? available - cost : null;

  return (
    <div style={{ display: 'grid', gap: 8 }}>
      <div className="bul-quota-summary num">
        {extraLeft ? <div className="bul-spot-stats-strip">{extraLeft}</div> : null}
        <div className="bul-spot-stats-strip">
          <span>
            {tr('Доступно:', 'Available:')}{' '}
            <b style={zeroBalance ? { color: 'var(--a-allin)' } : undefined}>
              {available != null ? `${fmtInt(available)} ${unit}` : '--'}
            </b>
          </span>
          <span>→</span>
          <span>
            {tr('Спишется:', 'Cost:')}{' '}
            <b style={{ color: overQuota ? 'var(--a-allin)' : 'var(--accent)' }}>
              {fmtInt(cost)} {unit}
            </b>
          </span>
          {remaining != null ? (
            <>
              <span>→</span>
              <span>
                {tr('Останется:', 'Remaining:')}{' '}
                <b style={remaining < 0 ? { color: 'var(--a-allin)' } : undefined}>
                  {fmtInt(remaining)} {unit}
                </b>
              </span>
            </>
          ) : null}
        </div>
      </div>

      {zeroBalance ? (
        <div className="bul-spot-warn bad" style={{ justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap' }}>
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, flex: '1 1 260px' }}>
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span>
              {tr(
                'Баланс на bulochka.gg исчерпан (0). Оформите подписку или докупите пакет на bulochka.gg.',
                'Your bulochka.gg balance is empty (0). Upgrade your subscription or top up hands on bulochka.gg.'
              )}
            </span>
          </span>
          <button
            type="button"
            className="pd-btn xs gold"
            onClick={() => openBulochkaTopup(topupTab)}
          >
            <ExternalLink size={12} />
            {tr('Докупить на bulochka.gg', 'Top up on bulochka.gg')}
          </button>
        </div>
      ) : overQuota && available != null ? (
        <div className="bul-spot-warn" style={{ justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap' }}>
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, flex: '1 1 260px' }}>
            <AlertTriangle size={14} style={{ flexShrink: 0 }} />
            <span>
              {tr(
                `Выбрано ${fmtInt(cost)} ${unit}, а на балансе доступно ${fmtInt(available)}.`,
                `Selected ${fmtInt(cost)} ${unit}, while only ${fmtInt(available)} are available.`
              )}
            </span>
          </span>
          <div className="bul-quota-warn-actions">
            {onFitToBalance && fitCap != null && fitCap > 0 ? (
              <button
                type="button"
                className="pd-btn xs gold"
                onClick={onFitToBalance}
              >
                {tr(`Подогнать под баланс (${fmtInt(fitCap)})`, `Fit balance (${fmtInt(fitCap)})`)}
              </button>
            ) : null}
            <button
              type="button"
              className="pd-btn xs"
              onClick={() => openBulochkaTopup(topupTab)}
            >
              <ExternalLink size={12} />
              {tr('Докупить на bulochka.gg', 'Top up on bulochka.gg')}
            </button>
          </div>
        </div>
      ) : null}
    </div>
  );
};
