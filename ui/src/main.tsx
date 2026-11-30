import React from 'react';
import ReactDOM from 'react-dom/client';
import './styles/tokens.css';
import './styles/global.css';
import './styles/cards.css';
import './styles/popups.css';
import './styles/replayer.css';
import './styles/views.css';
import './styles/bulochka.css';
import { I18nProvider } from './i18n';
import { ThemeProvider } from './theme';
import { App } from './App';
import { DetachedHandWindow } from './components/hand/DetachedHandWindow';

const isDetachedHand =
  typeof window !== 'undefined' &&
  new URLSearchParams(window.location.search).get('popout') === 'hand';

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <ThemeProvider>
      <I18nProvider>
        {isDetachedHand ? <DetachedHandWindow /> : <App />}
      </I18nProvider>
    </ThemeProvider>
  </React.StrictMode>
);
