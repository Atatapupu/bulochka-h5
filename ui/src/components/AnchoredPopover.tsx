import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { registerEscapeHandler } from '../utils/escapeStack';

export interface AnchoredPopoverProps {
  open: boolean;
  anchorRef: React.RefObject<HTMLElement | null>;
  onClose: () => void;
  align?: 'left' | 'right';
  offset?: number;
  className?: string;
  style?: React.CSSProperties;
  role?: React.AriaRole;
  ariaLabel?: string;
  children: React.ReactNode;
}

/**
 * Portal-rendered fixed popover anchored to a trigger element.
 * Escapes any ancestor `overflow: hidden` clipping (e.g. `.pots-section-card`, `.pop-stage`)
 * and automatically flips above the trigger or clamps horizontally to stay 100% inside the viewport.
 */
export const AnchoredPopover: React.FC<AnchoredPopoverProps> = ({
  open,
  anchorRef,
  onClose,
  align = 'left',
  offset = 6,
  className = '',
  style,
  role = 'dialog',
  ariaLabel,
  children,
}) => {
  const popRef = useRef<HTMLDivElement | null>(null);
  const [coords, setCoords] = useState<{ top: number; left: number; ready: boolean }>({
    top: -9999,
    left: -9999,
    ready: false,
  });

  useEffect(() => {
    if (!open) return;
    return registerEscapeHandler(onClose);
  }, [open, onClose]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: MouseEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (popRef.current?.contains(target)) return;
      if (anchorRef.current?.contains(target)) return;
      onClose();
    };
    document.addEventListener('mousedown', onPointerDown, true);
    return () => document.removeEventListener('mousedown', onPointerDown, true);
  }, [open, anchorRef, onClose]);

  useLayoutEffect(() => {
    if (!open) {
      setCoords((prev) => (prev.ready ? { ...prev, ready: false } : prev));
      return;
    }

    const updatePosition = () => {
      const anchor = anchorRef.current;
      const pop = popRef.current;
      if (!anchor || !pop) return;

      const aRect = anchor.getBoundingClientRect();
      const pRect = pop.getBoundingClientRect();
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      const pad = 8;

      const popW = Math.max(120, pRect.width);
      const popH = Math.max(40, pRect.height);

      let left = align === 'right' ? aRect.right - popW : aRect.left;
      if (left + popW > vw - pad) {
        left = vw - pad - popW;
      }
      if (left < pad) {
        left = pad;
      }

      const spaceBelow = vh - aRect.bottom - offset - pad;
      const spaceAbove = aRect.top - offset - pad;
      let top: number;
      if (popH <= spaceBelow || spaceBelow >= spaceAbove) {
        top = Math.min(aRect.bottom + offset, Math.max(pad, vh - pad - popH));
      } else {
        top = Math.max(pad, aRect.top - offset - popH);
      }

      const nextTop = Math.round(top);
      const nextLeft = Math.round(left);
      setCoords((prev) =>
        prev.top === nextTop && prev.left === nextLeft && prev.ready
          ? prev
          : { top: nextTop, left: nextLeft, ready: true }
      );
    };

    updatePosition();
    const raf = window.requestAnimationFrame(updatePosition);
    const ro = new ResizeObserver(updatePosition);
    if (popRef.current) ro.observe(popRef.current);

    window.addEventListener('resize', updatePosition);
    window.addEventListener('scroll', updatePosition, true);
    return () => {
      window.cancelAnimationFrame(raf);
      ro.disconnect();
      window.removeEventListener('resize', updatePosition);
      window.removeEventListener('scroll', updatePosition, true);
    };
  }, [open, anchorRef, align, offset]);

  if (!open || typeof document === 'undefined') return null;

  return createPortal(
    <div
      ref={popRef}
      className={className}
      role={role}
      aria-label={ariaLabel}
      style={{
        ...style,
        position: 'fixed',
        top: coords.top,
        left: coords.left,
        right: 'auto',
        bottom: 'auto',
        zIndex: 140,
        visibility: coords.ready ? 'visible' : 'hidden',
      }}
    >
      {children}
    </div>,
    document.body
  );
};
