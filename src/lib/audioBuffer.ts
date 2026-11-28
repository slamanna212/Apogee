export interface AudioBufferSettings {
  capacityMs: number;
  startMs: number;
  rebufferMs: number;
}

// Keep in sync with `BufferSettings::default` in src-tauri/src/playback/engine.rs.
export const DEFAULT_AUDIO_BUFFER: AudioBufferSettings = {
  capacityMs: 10000,
  startMs: 2000,
  rebufferMs: 150,
};

// Defaults shipped by earlier versions. Settings still exactly equal to one of these were
// never tuned by the user, so they are upgraded to the current defaults.
const PREVIOUS_DEFAULTS: AudioBufferSettings[] = [
  { capacityMs: 2000, startMs: 500, rebufferMs: 150 },
  { capacityMs: 5000, startMs: 1000, rebufferMs: 150 },
];

export function audioBufferError(value: AudioBufferSettings): string | null {
  if (![value.capacityMs, value.startMs, value.rebufferMs].every(Number.isInteger)) return 'Enter whole milliseconds for each value.';
  if (value.capacityMs < 100 || value.capacityMs > 10000) return 'Buffer capacity must be between 100 and 10,000 ms.';
  if (value.startMs < 50 || value.startMs > value.capacityMs) return 'Startup buffer must be at least 50 ms and no greater than capacity.';
  if (value.rebufferMs < 0 || value.rebufferMs >= value.startMs) return 'Rebuffer threshold must be at least 0 ms and less than the startup buffer.';
  return null;
}

export function normalizeAudioBuffer(value: unknown): AudioBufferSettings {
  const candidate = { ...DEFAULT_AUDIO_BUFFER, ...(typeof value === 'object' && value !== null ? value : {}) };
  // Upgrade the previous shipped defaults; retain custom tuning.
  const previousDefaults = PREVIOUS_DEFAULTS.some((d) =>
    candidate.capacityMs === d.capacityMs && candidate.startMs === d.startMs && candidate.rebufferMs === d.rebufferMs);
  return audioBufferError(candidate) || previousDefaults ? { ...DEFAULT_AUDIO_BUFFER } : candidate;
}
