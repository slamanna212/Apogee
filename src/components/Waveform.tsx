import { useEffect, useRef } from 'react';
import { listen } from '@tauri-apps/api/event';
import { debug as logDebug } from '@tauri-apps/plugin-log';
import { spectrumDisplayLevels } from '../lib/spectrumDisplay';
import { useSettingsStore } from '../stores/settingsStore';

const BASELINE = 0.08;
const REAL_LEVELS_STALE_MS = 1000;
/** While stopped the bars are static; colors are re-read at this cadence so a theme or
 *  artwork-tint change still repaints them, without a permanent 60fps loop over silence. */
const IDLE_REPAINT_MS = 250;

interface WaveformProps {
  /** true while playback status is 'playing' */
  active: boolean;
  bands?: number;
  size?: 'md' | 'sm';
  /** Two-stop tint across the bars, left to right. Any CSS colors, including var()
   *  references, so a transitioned custom property crossfades the bars too. */
  tint?: [string, string];
}

interface Geometry {
  barWidth: number;
  gap: number;
  height: number;
  width: number;
  edgeInset: number;
}

function geometry(size: 'md' | 'sm', bands: number): Geometry {
  const barWidth = size === 'sm' ? 2.5 : 3;
  const gap = size === 'sm' ? 2 : 3;
  const height = size === 'sm' ? 18 : 28;
  const edgeInset = 2;
  return { barWidth, gap, height, edgeInset, width: barWidth * bands + gap * (bands - 1) + edgeInset * 2 };
}

/**
 * Real per-band levels come from the Rust "waveform-levels" event. The playback
 * engine taps its own decoded PCM after EQ and volume and runs an FFT over it
 * (src-tauri/playback-core/src/analysis.rs), so the bars show what Apogee is
 * sending to the output device rather than everything the machine is playing.
 *
 * Rendered on a single canvas at device-pixel resolution. The bars used to be DOM
 * elements squashed with `transform: scaleY()`, which makes each one a compositor layer
 * rasterised at full height and then scaled. At fractional display scaling (125%/150%,
 * common on Windows) WebView2 left a thin full-height sliver at a layer edge - the line
 * at the visualizer's left edge. Drawing snapped rectangles into one canvas avoids layers
 * and fractional edges entirely, on every webview.
 *
 * Measured differences are expanded for readability at this small size. While
 * waiting for levels during playback, a breathing animation fills the gap.
 * Stopped playback parks the bars at their baseline.
 */
export function Waveform({ active, bands = 8, size = 'md', tint }: WaveformProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  // Hidden probes resolve the tint (including var() references inherited from the rail,
  // mid-transition) to concrete computed colors the canvas can paint with.
  const startProbeRef = useRef<HTMLSpanElement | null>(null);
  const endProbeRef = useRef<HTMLSpanElement | null>(null);
  const realLevelsRef = useRef<number[] | null>(null);
  const lastRealAtRef = useRef(0);
  const geo = geometry(size, bands);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    listen<number[]>('waveform-levels', (e) => {
      realLevelsRef.current = e.payload;
      lastRealAtRef.current = performance.now();
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    const canvas = canvasRef.current;
    const ctx = canvas?.getContext('2d');
    if (!canvas || !ctx) return;
    const { barWidth, gap, height, width, edgeInset } = geometry(size, bands);

    /** Draws bars at the given 0..1 heights (already including BASELINE). Returns the
     *  device-pixel bar heights, for diagnostics. */
    function draw(scales: readonly number[]): number[] {
      if (!canvas || !ctx) return [];
      const dpr = window.devicePixelRatio || 1;
      const pixelWidth = Math.max(1, Math.round(width * dpr));
      const pixelHeight = Math.max(1, Math.round(height * dpr));
      // Resizing also clears; it follows DPI changes such as a move to another monitor.
      if (canvas.width !== pixelWidth || canvas.height !== pixelHeight) {
        canvas.width = pixelWidth;
        canvas.height = pixelHeight;
      } else {
        ctx.clearRect(0, 0, pixelWidth, pixelHeight);
      }

      const start = startProbeRef.current ? getComputedStyle(startProbeRef.current).color : '';
      const end = endProbeRef.current ? getComputedStyle(endProbeRef.current).color : start;
      const barPixels = Math.max(1, Math.round(barWidth * dpr));
      const xOf = (i: number) => Math.round((edgeInset + i * (barWidth + gap)) * dpr);
      if (bands > 1 && start !== end) {
        const gradient = ctx.createLinearGradient(
          xOf(0) + barPixels / 2, 0, xOf(bands - 1) + barPixels / 2, 0,
        );
        gradient.addColorStop(0, start);
        gradient.addColorStop(1, end);
        ctx.fillStyle = gradient;
      } else {
        ctx.fillStyle = start;
      }

      const minHeight = Math.min(barPixels, pixelHeight);
      const heights: number[] = [];
      for (let i = 0; i < bands; i++) {
        const scale = Math.max(0, Math.min(1, scales[i] ?? BASELINE));
        const h = Math.max(minHeight, Math.round(scale * pixelHeight));
        const x = xOf(i);
        const y = Math.round((pixelHeight - h) / 2);
        const radius = Math.min(barPixels / 2, h / 2);
        ctx.beginPath();
        if (typeof ctx.roundRect === 'function') ctx.roundRect(x, y, barPixels, h, radius);
        else ctx.rect(x, y, barPixels, h);
        ctx.fill();
        heights.push(h);
      }
      return heights;
    }

    const parked = Array<number>(bands).fill(BASELINE);
    if (!active) {
      // Nothing to animate while stopped; just keep the parked bars' colors current.
      draw(parked);
      const timer = window.setInterval(() => draw(parked), IDLE_REPAINT_MS);
      return () => window.clearInterval(timer);
    }

    let raf: number;
    const start = performance.now();
    let previous = start;
    let lastDiagnostic = start;
    const displayed = Array<number>(bands).fill(0);
    const scales = Array<number>(bands).fill(BASELINE);

    function tick(now: number) {
      const t = (now - start) / 1000;
      const elapsed = Math.min((now - previous) / 1000, 0.1);
      previous = now;
      const hasFreshLevels = now - lastRealAtRef.current < REAL_LEVELS_STALE_MS;
      const realLevels = hasFreshLevels ? realLevelsRef.current : null;
      const targets = realLevels && realLevels.length > 0
        ? spectrumDisplayLevels(realLevels, bands)
        : null;

      for (let i = 0; i < bands; i++) {
        let amplitude = 0;
        if (targets) {
          amplitude = targets[i];
        } else {
          // No levels yet (buffering, or the analysis has not produced a window).
          const phase = i * 0.7;
          const speed = 1 + (i % 3) * 0.25;
          amplitude = 0.3 + 0.25 * ((Math.sin(t * speed * 4 + phase) + 1) / 2);
        }
        // A quick rise preserves transients. Time-based easing keeps movement
        // consistent across refresh rates.
        const tau = amplitude > displayed[i] ? 0.025 : 0.12;
        displayed[i] += (amplitude - displayed[i]) * (1 - Math.exp(-elapsed / tau));
        scales[i] = BASELINE + displayed[i] * (1 - BASELINE);
      }
      const heights = draw(scales);

      if (now - lastDiagnostic >= 5000 && useSettingsStore.getState().settings.verboseLogging) {
        lastDiagnostic = now;
        void logDebug(`spectrum display: ${JSON.stringify({
          size, bands, fresh: hasFreshLevels, levels: realLevels, targets,
          devicePixelRatio: window.devicePixelRatio,
          canvas: canvas ? { width: canvas.width, height: canvas.height } : null,
          barHeightsPx: heights,
        })}`).catch(() => {});
      }

      raf = requestAnimationFrame(tick);
    }
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [active, bands, size]);

  const startColor = tint ? tint[0] : 'var(--app-accent2)';
  const endColor = tint ? tint[1] : startColor;

  return (
    <div style={{ position: 'relative', width: geo.width, height: geo.height, flex: 'none' }}>
      <canvas
        ref={canvasRef}
        aria-hidden="true"
        style={{ display: 'block', width: geo.width, height: geo.height }}
      />
      <span ref={startProbeRef} aria-hidden="true" style={{ display: 'none', color: startColor }} />
      <span ref={endProbeRef} aria-hidden="true" style={{ display: 'none', color: endColor }} />
    </div>
  );
}
