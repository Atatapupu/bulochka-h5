import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown } from 'lucide-react';
import { useI18n } from '../i18n';
import { registerEscapeHandler } from '../utils/escapeStack';

export interface PdSelectOption<T extends string = string> {
  value: T;
  label: string;
  selectedLabel?: string;
}

interface PdSelectProps<T extends string = string> {
  id?: string;
  testId?: string;
  value: T;
  onChange: (value: T) => void;
  options: Array<PdSelectOption<T>>;
  placeholder?: string;
  ariaLabel?: string;
  title?: string;
  className?: string;
  style?: React.CSSProperties;
  disabled?: boolean;
  size?: 'xs' | 'sm' | 'md';
  fullWidth?: boolean;
}

export function PdSelect<T extends string = string>({
  id,
  testId,
  value,
  onChange,
  options,
  placeholder,
  ariaLabel,
  title,
  className = '',
  style,
  disabled = false,
  size = 'md',
  fullWidth = false,
}: PdSelectProps<T>) {
  const { tr } = useI18n();
  const effectivePlaceholder = placeholder ?? tr('Выбрать...', 'Select...');
  const [open, setOpen] = useState(false);
  const [activeIdx, setActiveIdx] = useState(0);
  const activeIdxRef = useRef(0);
  activeIdxRef.current = activeIdx;
  const [menuPos, setMenuPos] = useState<{
    top: number;
    left: number;
    minWidth: number;
    maxHeight: number;
  } | null>(null);

  const btnRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);

  const selectedIdx = useMemo(
    () => options.findIndex((o) => o.value === value),
    [options, value]
  );
  const selectedOpt = selectedIdx >= 0 ? options[selectedIdx] : null;
  const displayLabel = selectedOpt?.selectedLabel ?? selectedOpt?.label ?? effectivePlaceholder;

  const updateMenuPosition = () => {
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const estH = Math.min(280, Math.max(44, options.length * 32 + 12));
    const spaceBelow = window.innerHeight - rect.bottom - 8;
    const spaceAbove = rect.top - 8;
    const openUp = spaceBelow < Math.min(estH, 160) && spaceAbove > spaceBelow;
    const maxHeight = Math.max(110, Math.min(280, openUp ? spaceAbove - 4 : spaceBelow - 4));
    const minWidth = Math.max(rect.width, 130);
    const maxWidth = Math.min(380, window.innerWidth - 16);
    const clampedLeft = Math.max(
      8,
      Math.min(rect.left, window.innerWidth - Math.min(minWidth, maxWidth) - 8)
    );
    const top = openUp
      ? Math.max(8, rect.top - Math.min(estH, maxHeight) - 4)
      : rect.bottom + 4;
    setMenuPos({ top, left: clampedLeft, minWidth: Math.min(minWidth, maxWidth), maxHeight });
  };

  useLayoutEffect(() => {
    if (!open) return;
    setActiveIdx(selectedIdx >= 0 ? selectedIdx : 0);
    updateMenuPosition();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, options.length]);

  // Clamp against real rendered menu width so wide option labels never clip off the right edge
  useLayoutEffect(() => {
    if (!open || !menuPos || !menuRef.current) return;
    const actualW = menuRef.current.getBoundingClientRect().width;
    const maxLeft = Math.max(8, window.innerWidth - actualW - 8);
    if (menuPos.left > maxLeft + 0.5) {
      setMenuPos((prev) => (prev ? { ...prev, left: maxLeft } : prev));
    }
  }, [open, menuPos]);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (btnRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      setOpen(false);
    };
    const onResize = () => setOpen(false);
    const onScroll = (e: Event) => {
      if (menuRef.current && e.target instanceof Node && menuRef.current.contains(e.target)) {
        return;
      }
      setOpen(false);
    };
    const unregEsc = registerEscapeHandler(() => {
      setOpen(false);
      btnRef.current?.focus();
    });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx((i) => (options.length ? (i + 1) % options.length : 0));
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx((i) => (options.length ? (i - 1 + options.length) % options.length : 0));
      } else if (e.key === 'Home') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx(0);
      } else if (e.key === 'End') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx(Math.max(0, options.length - 1));
      } else if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        const opt = options[activeIdxRef.current];
        if (opt) {
          onChange(opt.value);
          setOpen(false);
          btnRef.current?.focus();
        }
      }
    };
    window.addEventListener('mousedown', onDown);
    window.addEventListener('resize', onResize);
    window.addEventListener('scroll', onScroll, true);
    window.addEventListener('keydown', onKey, true);
    return () => {
      unregEsc();
      window.removeEventListener('mousedown', onDown);
      window.removeEventListener('resize', onResize);
      window.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('keydown', onKey, true);
    };
  }, [open, options, onChange]);

  const sizeCls = size === 'xs' ? 'xs' : size === 'sm' ? 'sm' : '';

  return (
    <>
      <button
        id={id}
        data-testid={testId}
        ref={btnRef}
        type="button"
        role="combobox"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-label={ariaLabel}
        title={title || displayLabel}
        disabled={disabled}
        className={`pd-select-btn ${sizeCls} ${fullWidth ? 'full' : ''} ${className}`.trim()}
        style={style}
        onClick={() => {
          if (!disabled) setOpen((v) => !v);
        }}
        onKeyDown={(e) => {
          if (!open && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
            e.preventDefault();
            e.stopPropagation();
            setOpen(true);
          }
        }}
      >
        <span className="pd-select-label">{displayLabel}</span>
        <ChevronDown size={13} className="pd-select-chevron" aria-hidden="true" />
      </button>

      {open && menuPos
        ? createPortal(
            <div
              ref={menuRef}
              role="listbox"
              aria-label={ariaLabel}
              className="pd-select-menu"
              onMouseDown={(e) => e.stopPropagation()}
              style={{
                position: 'fixed',
                top: menuPos.top,
                left: menuPos.left,
                minWidth: menuPos.minWidth,
                maxWidth: Math.min(380, window.innerWidth - 16),
                maxHeight: menuPos.maxHeight,
                zIndex: 150,
              }}
            >
              {options.map((opt, idx) => {
                const isSelected = opt.value === value;
                const isActive = idx === activeIdx;
                return (
                  <button
                    key={`${opt.value}-${idx}`}
                    type="button"
                    role="option"
                    aria-selected={isSelected}
                    className={`pd-select-opt ${isSelected ? 'selected' : ''} ${
                      isActive ? 'active' : ''
                    }`}
                    onMouseEnter={() => setActiveIdx(idx)}
                    onClick={() => {
                      onChange(opt.value);
                      setOpen(false);
                      btnRef.current?.focus();
                    }}
                  >
                    <span className="pd-select-opt-text">{opt.label}</span>
                    {isSelected ? <Check size={13} style={{ flex: 'none' }} /> : null}
                  </button>
                );
              })}
            </div>,
            document.body
          )
        : null}
    </>
  );
}
