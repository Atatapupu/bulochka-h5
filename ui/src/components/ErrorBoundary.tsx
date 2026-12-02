import React from 'react';
import { getActiveUiLang } from '../i18n';

interface ErrorBoundaryProps {
  children: React.ReactNode;
  scopeLabel?: string;
  resetKey?: string | number;
  onReset?: () => void;
  compact?: boolean;
}

interface ErrorBoundaryState {
  error: Error | null;
}

export class ErrorBoundary extends React.Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, info: React.ErrorInfo): void {
    console.error('[ErrorBoundary]', this.props.scopeLabel ?? 'app', error, info.componentStack);
  }

  componentDidUpdate(prevProps: ErrorBoundaryProps): void {
    if (this.state.error && prevProps.resetKey !== this.props.resetKey) {
      this.setState({ error: null });
    }
  }

  private handleRetry = () => {
    this.setState({ error: null });
    this.props.onReset?.();
  };

  render(): React.ReactNode {
    const { error } = this.state;
    if (!error) return this.props.children;
    const isEn = getActiveUiLang() === 'en';
    const scope = this.props.scopeLabel ? ` (${this.props.scopeLabel})` : '';
    const msg = error.message || String(error);

    return (
      <div
        role="alert"
        style={{
          margin: this.props.compact ? 12 : '32px auto',
          maxWidth: 560,
          padding: this.props.compact ? '16px 18px' : '24px 26px',
          borderRadius: 10,
          background: 'var(--panel, #1a1d20)',
          border: '1px solid var(--danger-border, rgba(224, 82, 82, 0.45))',
          color: 'var(--text, #efebe4)',
          display: 'grid',
          gap: 12,
        }}
      >
        <div style={{ fontSize: 15, fontWeight: 700, color: 'var(--a-allin, #e05252)' }}>
          {isEn
            ? `Something went wrong while rendering${scope}`
            : `Произошла ошибка при отображении${scope}`}
        </div>
        <div style={{ fontSize: 13, color: 'var(--dim, #aaa8a3)', lineHeight: 1.45 }}>
          {isEn
            ? 'The rest of your workspace data is safe. You can retry rendering this panel or reload the window.'
            : 'Данные базы и настройки не затронуты. Попробуйте перерисовать этот блок или перезагрузить окно.'}
        </div>
        <details style={{ fontSize: 12, color: 'var(--dim, #aaa8a3)' }}>
          <summary style={{ cursor: 'pointer', userSelect: 'none' }}>
            {isEn ? 'Error details' : 'Подробности ошибки'}
          </summary>
          <pre
            style={{
              marginTop: 8,
              padding: '8px 10px',
              borderRadius: 6,
              background: 'var(--bg-deep, #0b0d0f)',
              color: 'var(--text, #efebe4)',
              whiteSpace: 'pre-wrap',
              wordBreak: 'break-word',
              fontSize: 11.5,
              maxHeight: 180,
              overflow: 'auto',
            }}
          >
            {msg}
          </pre>
        </details>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button type="button" className="pd-btn sm gold" onClick={this.handleRetry}>
            {isEn ? 'Try again' : 'Попробовать снова'}
          </button>
          <button
            type="button"
            className="pd-btn sm"
            onClick={() => window.location.reload()}
          >
            {isEn ? 'Reload window' : 'Перезагрузить'}
          </button>
        </div>
      </div>
    );
  }
}
