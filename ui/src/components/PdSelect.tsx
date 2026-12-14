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

export const PathTailText: React.FC<{ text: string }> = ({ text }) => {
  const slashIdx = text.lastIndexOf('/');
  if (slashIdx <= 0 || slashIdx >= text.length - 1) {
    return <>{text}</>;
  }
  return (
    <span className="pd-path-tail">
      <span className="pd-path-prefix">{text.slice(0, slashIdx)}</span>
      <span className="pd-path-leaf">/{text.slice(slashIdx + 1)}</span>
    </span>
  );
};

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
  searchable?: boolean;
  searchPlaceholder?: string;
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
  searchable,
  searchPlaceholder,
}: PdSelectProps<T>) {
  const { tr } = useI18n();
  const effectivePlaceholder = placeholder ?? tr('Выбрать...', 'Select...');
  const isSearchable = searchable === true || (searchable !== false && options.length > 10);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [activeIdx, setActiveIdx] = useState(0);
  const activeIdxRef = useRef(0);
  activeIdxRef.current = activeIdx;
  const [menuPos, setMenuPos] = useState<{
    top?: number;
    bottom?: number;
    left: number;
    minWidth: number;
    maxHeight: number;
  } | null>(null);

  const btnRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);

  const selectedIdx = useMemo(
    () => options.findIndex((o) => o.value === value),
    [options, value]
  );
  const selectedOpt = selectedIdx >= 0 ? options[selectedIdx] : null;
  const displayLabel = selectedOpt?.selectedLabel ?? selectedOpt?.label ?? effectivePlaceholder;

  const filteredOptions = useMemo(() => {
    if (!isSearchable) return options;
    const q = query.trim().toLowerCase();
    if (!q) return options;
    return options.filter((o) => {
      if (o.label.toLowerCase().includes(q)) return true;
      if (o.selectedLabel && o.selectedLabel.toLowerCase().includes(q)) return true;
      return String(o.value).toLowerCase().includes(q);
    });
  }, [isSearchable, options, query]);

  const updateMenuPosition = () => {
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const maxCap = isSearchable ? 320 : 280;
    const estH = Math.min(maxCap, Math.max(44, options.length * 32 + (isSearchable ? 50 : 12)));
    const spaceBelow = window.innerHeight - rect.bottom - 8;
    const spaceAbove = rect.top - 8;
    const openUp = spaceBelow < Math.min(estH, 160) && spaceAbove > spaceBelow;
    const maxHeight = Math.max(isSearchable ? 140 : 110, Math.min(maxCap, openUp ? spaceAbove - 4 : spaceBelow - 4));
    const minWidth = Math.max(rect.width, isSearchable ? 180 : 130);
    const maxWidth = Math.min(380, window.innerWidth - 16);
    const clampedLeft = Math.max(
      8,
      Math.min(rect.left, window.innerWidth - Math.min(minWidth, maxWidth) - 8)
    );
    if (openUp) {
      setMenuPos({
        bottom: Math.max(8, window.innerHeight - rect.top + 4),
        left: clampedLeft,
        minWidth: Math.min(minWidth, maxWidth),
        maxHeight,
      });
    } else {
      setMenuPos({
        top: rect.bottom + 4,
        left: clampedLeft,
        minWidth: Math.min(minWidth, maxWidth),
        maxHeight,
      });
    }
  };

  useLayoutEffect(() => {
    if (!open) {
      setQuery('');
      return;
    }
    setActiveIdx(selectedIdx >= 0 ? selectedIdx : 0);
    updateMenuPosition();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, options.length, isSearchable]);

  useEffect(() => {
    if (!open || !isSearchable) return;
    const timer = window.setTimeout(() => {
      searchInputRef.current?.focus({ preventScroll: true });
    }, 0);
    return () => window.clearTimeout(timer);
  }, [open, isSearchable]);

  useEffect(() => {
    if (!open) return;
    setActiveIdx((prev) => {
      if (filteredOptions.length === 0) return 0;
      if (query.trim()) return 0;
      return Math.min(prev, filteredOptions.length - 1);
    });
  }, [open, query, filteredOptions.length]);

  useEffect(() => {
    if (!open || !menuRef.current) return;
    menuRef.current.querySelector<HTMLElement>('.pd-select-opt.active')?.scrollIntoView({ block: 'nearest' });
  }, [open, activeIdx]);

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
      const inSearchInput = Boolean(
        searchInputRef.current && document.activeElement === searchInputRef.current
      );
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx((i) => (filteredOptions.length ? (i + 1) % filteredOptions.length : 0));
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx((i) =>
          filteredOptions.length ? (i - 1 + filteredOptions.length) % filteredOptions.length : 0
        );
      } else if (e.key === 'Home' && !inSearchInput) {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx(0);
      } else if (e.key === 'End' && !inSearchInput) {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        setActiveIdx(Math.max(0, filteredOptions.length - 1));
      } else if (e.key === 'Enter' || (e.key === ' ' && !inSearchInput)) {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        const opt = filteredOptions[activeIdxRef.current] ?? filteredOptions[0];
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
  }, [open, filteredOptions, onChange]);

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
        <span className="pd-select-label">
          <PathTailText text={displayLabel} />
        </span>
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
                ...(menuPos.top != null ? { top: menuPos.top } : {}),
                ...(menuPos.bottom != null ? { bottom: menuPos.bottom } : {}),
                left: menuPos.left,
                minWidth: menuPos.minWidth,
                maxWidth: Math.min(380, window.innerWidth - 16),
                maxHeight: menuPos.maxHeight,
                zIndex: 150,
              }}
            >
              {isSearchable ? (
                <div className="pd-select-search-wrap">
                  <input
                    ref={searchInputRef}
                    type="text"
                    className="pd-input xs pd-select-search"
                    value={query}
                    onChange={(e) => setQuery(e.target.value)}
                    placeholder={searchPlaceholder ?? tr('Поиск...', 'Search...')}
                    aria-label={searchPlaceholder ?? tr('Поиск в списке', 'Search options')}
                  />
                </div>
              ) : null}
              <div className="pd-select-list">
                {filteredOptions.length === 0 ? (
                  <div className="pd-select-empty">{tr('Ничего не найдено', 'No matches')}</div>
                ) : (
                  filteredOptions.map((opt, idx) => {
                    const isSelected = opt.value === value;
                    const isActive = idx === activeIdx;
                    return (
                      <button
                        key={`${opt.value}-${idx}`}
                        type="button"
                        role="option"
                        aria-selected={isSelected}
                        title={opt.label}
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
                        <span className="pd-select-opt-text">
                          <PathTailText text={opt.label} />
                        </span>
                        {isSelected ? <Check size={13} style={{ flex: 'none' }} /> : null}
                      </button>
                    );
                  })
                )}
              </div>
            </div>,
            document.body
          )
        : null}
    </>
  );
}
