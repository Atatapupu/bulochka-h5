import React, { useEffect, useRef } from 'react';
import { X } from 'lucide-react';
import { useI18n } from '../i18n';
import { registerEscapeHandler } from '../utils/escapeStack';

interface ModalProps {
  open: boolean;
  onClose: () => void;
  closeOnBackdrop?: boolean;
  title?: React.ReactNode;
  size?: 'normal' | 'wide' | 'xl' | 'full';
  headerExtra?: React.ReactNode;
  footer?: React.ReactNode;
  noBodyPadding?: boolean;
  modalClassName?: string;
  modalStyle?: React.CSSProperties;
  modalRef?: React.Ref<HTMLDivElement>;
  modalOverlay?: React.ReactNode;
  children: React.ReactNode;
}

export const Modal: React.FC<ModalProps> = ({
  open,
  onClose,
  closeOnBackdrop = true,
  title,
  size = 'normal',
  headerExtra,
  footer,
  noBodyPadding = false,
  modalClassName,
  modalStyle,
  modalRef,
  modalOverlay,
  children,
}) => {
  const { tr } = useI18n();
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const backdropDownRef = useRef(false);

  useEffect(() => {
    if (!open) return;
    return registerEscapeHandler(() => onCloseRef.current());
  }, [open]);

  if (!open) return null;

  return (
    <div
      className={`pd-modal-backdrop${size === 'full' ? ' is-full' : ''}`}
      role="dialog"
      aria-modal="true"
      onMouseDown={(e) => {
        backdropDownRef.current = e.target === e.currentTarget;
      }}
      onClick={(e) => {
        const startedOnBackdrop = backdropDownRef.current;
        backdropDownRef.current = false;
        if (closeOnBackdrop && startedOnBackdrop && e.target === e.currentTarget) {
          onClose();
        }
      }}
    >
      <div
        ref={modalRef}
        className={`pd-modal${size === 'wide' ? ' wide' : size === 'xl' ? ' xl' : size === 'full' ? ' full' : ''}${modalClassName ? ` ${modalClassName}` : ''}`}
        style={modalStyle}
      >
        {title || headerExtra ? (
          <div className="pd-modal-head">
            <div className="pd-modal-head-title">
              {typeof title === 'string' ? <h3>{title}</h3> : title}
            </div>
            <div className="pd-modal-head-actions">
              {headerExtra ? <div className="pd-modal-head-extra">{headerExtra}</div> : null}
              <button
                type="button"
                className="pd-btn sm ghost icon-only"
                style={{ flex: 'none' }}
                onClick={onClose}
                aria-label={tr('Закрыть', 'Close')}
              >
                <X size={16} />
              </button>
            </div>
          </div>
        ) : null}
        <div
          className="pd-modal-body"
          style={noBodyPadding ? { padding: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' } : undefined}
        >
          {children}
        </div>
        {footer ? <div className="pd-modal-foot">{footer}</div> : null}
        {modalOverlay}
      </div>
    </div>
  );
};

export interface ToastMessage {
  id: number;
  tone: 'info' | 'good' | 'bad';
  text: string;
}

export const ToastStack: React.FC<{
  toasts: ToastMessage[];
  onDismiss: (id: number) => void;
}> = ({ toasts, onDismiss }) => {
  const { tr } = useI18n();
  if (toasts.length === 0) return null;
  return (
    <div className="pd-toast-stack" role="status" aria-live="polite">
      {toasts.map((t) => (
        <div key={t.id} className={`pd-toast ${t.tone}`}>
          <span>{t.text}</span>
          <button
            type="button"
            className="pd-btn xs ghost icon-only"
            onClick={() => onDismiss(t.id)}
            aria-label={tr('Скрыть', 'Dismiss')}
          >
            <X size={13} />
          </button>
        </div>
      ))}
    </div>
  );
};
