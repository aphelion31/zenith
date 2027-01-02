// Purpose: Plays the recorded session around one error.
// Caller: the issue page.
// Dependencies: @grafana/rrweb, which rebuilds the page in a frame sandboxed without scripts.
// Side effects: none. The recorded page may load its pictures and styles from where it came from.
import '@grafana/rrweb/dist/style.css';

import { css } from '@emotion/css';
import { useEffect, useRef, useState } from 'react';
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { Replayer } from '@grafana/rrweb';
import { Alert, Button, LoadingPlaceholder, Stack, Text } from '@grafana/ui';

import { readReplay } from './api';

type Events = Array<Exclude<ConstructorParameters<typeof Replayer>[0][number], string>>;

/** From the first full picture of the page, or nothing when the recording holds none. */
function playable(events: string[]): Events {
  const parsed: Events = events.flatMap((text) => {
    try {
      return [JSON.parse(text)];
    } catch {
      return [];
    }
  });
  const snapshot = parsed.findIndex((event) => event.type === 2);
  if (snapshot < 0) {
    return [];
  }
  // The event before a snapshot says how large the window was.
  return parsed.slice(parsed[snapshot - 1]?.type === 4 ? snapshot - 1 : snapshot);
}

const clock = (ms: number) => {
  const seconds = Math.max(0, Math.round(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
};

function Player({ events, at }: { events: Events; at: number }) {
  const box = useRef<HTMLDivElement>(null);
  const player = useRef<Replayer>(undefined);
  const [playing, setPlaying] = useState(false);
  const [time, setTime] = useState(0);
  const start = events[0].timestamp;
  const length = events[events.length - 1].timestamp - start;
  // A few seconds before the error.
  const error = Math.min(Math.max(at - start - 5000, 0), length);

  useEffect(() => {
    const root = box.current!;
    const replayer = new Replayer(events, { root, showWarning: false, skipInactive: true, mouseTail: false });
    player.current = replayer;
    // The recorded window is shrunk to the width there is.
    replayer.on('resize', (size) => {
      const { width, height } = size as { width: number; height: number };
      const scale = Math.min(1, root.clientWidth / width);
      replayer.wrapper.style.transform = `scale(${scale})`;
      replayer.wrapper.style.transformOrigin = 'top left';
      root.style.height = `${height * scale}px`;
    });
    replayer.on('finish', () => setPlaying(false));
    replayer.pause(error);
    setTime(error);
    return () => {
      replayer.destroy();
      root.replaceChildren();
    };
  }, [events, error]);

  useEffect(() => {
    if (!playing) {
      return;
    }
    const tick = window.setInterval(() => setTime(Math.min(player.current?.getCurrentTime() ?? 0, length)), 250);
    return () => window.clearInterval(tick);
  }, [playing, length]);

  const seek = (to: number) => {
    setTime(to);
    if (playing) {
      player.current?.play(to);
    } else {
      player.current?.pause(to);
    }
  };

  return (
    <Stack direction="column" gap={1}>
      <Stack gap={1} alignItems="center">
        <Button
          icon={playing ? 'pause' : 'play'}
          onClick={() => {
            if (playing) {
              player.current?.pause();
            } else {
              player.current?.play(time >= length ? 0 : time);
            }
            setPlaying(!playing);
          }}
        >
          {playing ? t('zenith.issues.replay.pause', 'Pause') : t('zenith.issues.replay.play', 'Play')}
        </Button>
        <Button variant="secondary" onClick={() => seek(error)}>
          {t('zenith.issues.replay.to-error', 'Go to the error')}
        </Button>
        <input
          type="range"
          className={styles.seek}
          aria-label={t('zenith.issues.replay.position', 'Position')}
          aria-valuetext={clock(time)}
          min={0}
          max={length}
          value={time}
          onChange={(e) => seek(Number(e.currentTarget.value))}
        />
        <Text variant="bodySmall">{`${clock(time)} / ${clock(length)}`}</Text>
      </Stack>
      <div ref={box} className={styles.screen} />
    </Stack>
  );
}

export function ReplayView({ session, received, at }: { session: string; received: number; at: number }) {
  const found = useAsync(async () => {
    const replay = await readReplay(session, received);
    const recordings = replay.recordings
      .map(({ events }) => playable(events))
      .filter((events) => events.length > 1);
    // The one that was running when the error happened.
    const events = recordings.find((one) => one[0].timestamp <= at && at <= one[one.length - 1].timestamp);
    return { ...replay, events: events ?? recordings[0] };
  }, [session, received, at]);
  const value = found.value;

  return (
    <Stack direction="column" gap={1}>
      {found.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
      {found.error && (
        <Alert severity="error" title={t('zenith.issues.replay.failed', 'Could not load the replay')} />
      )}
      {value && (value.corrupt > 0 || value.missing > 0 || value.truncated) && (
        <Alert severity="warning" title={t('zenith.issues.replay.incomplete', 'This replay is incomplete')}>
          {t('zenith.issues.replay.lost', 'Events missing: {{missing}}, damaged: {{corrupt}}', {
            missing: value.missing,
            corrupt: value.corrupt,
          })}
        </Alert>
      )}
      {value &&
        (value.events ? (
          <Player events={value.events} at={at} />
        ) : (
          <Text color="secondary">
            {t('zenith.issues.replay.none', 'There is no recording of this session that can be played')}
          </Text>
        ))}
    </Stack>
  );
}

const styles = {
  seek: css({ flex: 1, minWidth: 80 }),
  screen: css({ position: 'relative', overflow: 'hidden', minHeight: 40 }),
};
