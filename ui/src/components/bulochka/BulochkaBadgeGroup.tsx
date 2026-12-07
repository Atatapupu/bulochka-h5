import React from 'react';
import { MessageSquare } from 'lucide-react';
import type { BulochkaBadgeRecord, BulochkaHandStateResponse } from '../../api/types';

export function badgeFromHandState(st: BulochkaHandStateResponse): BulochkaBadgeRecord | null {
  const meta = st.eval_meta;
  const hasAsk = (st.asks ?? []).some((a) => a.status === 'done');
  if (!meta && !hasAsk) return null;
  return {
    hand_uid: st.hand_uid,
    worst_zone: meta?.worst_zone ?? 'none',
    primary_topic: meta?.primary_topic ?? '',
    min_hero_prob: meta?.min_hero_prob ?? 1,
    reviewed: Boolean(meta?.reviewed),
    starred: Boolean(meta?.starred),
    has_ask: hasAsk,
  };
}

interface BulochkaBadgeGroupProps {
  badge?: BulochkaBadgeRecord | null;
  lang: 'ru' | 'en';
  testId?: string;
  style?: React.CSSProperties;
}

export const BulochkaBadgeGroup: React.FC<BulochkaBadgeGroupProps> = ({
  badge,
  lang,
  testId,
  style,
}) => {
  if (!badge) return null;
  const isMistake = badge.worst_zone === '<10%' || badge.worst_zone === '10-20%';
  const isOk = badge.worst_zone === 'ok';
  if (!isMistake && !isOk && !badge.has_ask) return null;

  const zoneCls =
    badge.worst_zone === '<10%'
      ? 'zone-red'
      : badge.worst_zone === '10-20%'
        ? 'zone-warn'
        : 'zone-ok';
  const topicPart = badge.primary_topic ? ` · ${badge.primary_topic}` : '';
  const revPart = badge.reviewed
    ? lang === 'ru'
      ? ' · Разобрана'
      : ' · Reviewed'
    : '';
  const titleText = `Bulochka.gg Вычитка: ${isOk ? 'OK' : badge.worst_zone}${topicPart}${revPart}`;

  return (
    <span
      className="hstrip-bul-group"
      data-testid={testId}
      data-zone={badge.worst_zone}
      data-reviewed={badge.reviewed ? '1' : '0'}
      style={style}
    >
      {isMistake || isOk ? (
        <span
          className={`hstrip-bul-badge ${zoneCls}${badge.reviewed ? ' is-reviewed' : ''}`}
          title={titleText}
        >
          {isOk ? 'OK' : badge.worst_zone}
        </span>
      ) : null}
      {badge.has_ask ? (
        <span
          className="hstrip-bul-badge has-ask"
          title={
            lang === 'ru'
              ? 'Есть разбор Булочки по этой раздаче'
              : 'Has Bulochka AI review'
          }
        >
          <MessageSquare size={9} />
        </span>
      ) : null}
    </span>
  );
};
