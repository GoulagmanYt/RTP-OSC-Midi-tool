import type { AudioConfig, VstEqSettings, VstPluginEntry } from "../../api-types";

export const BUNDLED_VST_EQ_KEY = "__bundled_default__";

export const EQ_RANGES = {
  gain: { min: -18, max: 18, step: 0.1 },
  lowFrequency: { min: 40, max: 500, step: 1 },
  midFrequency: { min: 100, max: 10_000, step: 1 },
  highFrequency: { min: 2_000, max: 16_000, step: 1 },
  q: { min: 0.2, max: 10, step: 0.01 },
} as const;

export function createDefaultVstEqSettings(): VstEqSettings {
  return {
    enabled: false,
    lowShelf: { frequencyHz: 120, gainDb: 0 },
    midPeak: { frequencyHz: 1_000, gainDb: 0, q: 1 },
    highShelf: { frequencyHz: 8_000, gainDb: 0 },
  };
}

export function getVstEqKey(audio: AudioConfig, selectedPlugin: VstPluginEntry | null): string {
  return selectedPlugin?.id || audio.vstPluginId || BUNDLED_VST_EQ_KEY;
}

export function frequencyToSlider(frequency: number, minimum: number, maximum: number): number {
  if (!Number.isFinite(frequency) || frequency <= 0 || minimum <= 0 || maximum <= minimum) {
    return 0;
  }
  const clamped = Math.max(minimum, Math.min(maximum, frequency));
  return (Math.log(clamped / minimum) / Math.log(maximum / minimum)) * 1_000;
}

export function sliderToFrequency(value: number, minimum: number, maximum: number): number {
  if (!Number.isFinite(value) || minimum <= 0 || maximum <= minimum) {
    return minimum;
  }
  const clamped = Math.max(0, Math.min(1_000, value));
  return Math.round(minimum * Math.pow(maximum / minimum, clamped / 1_000));
}

type Biquad = { b0: number; b1: number; b2: number; a1: number; a2: number };

const IDENTITY: Biquad = { b0: 1, b1: 0, b2: 0, a1: 0, a2: 0 };

// Keep these limits and fallback values aligned with VstEqSettings::normalized.
function finiteClamp(value: number, fallback: number, minimum: number, maximum: number): number {
  return Math.max(minimum, Math.min(maximum, Number.isFinite(value) ? value : fallback));
}

function normalize(b0: number, b1: number, b2: number, a0: number, a1: number, a2: number): Biquad {
  if (!Number.isFinite(a0) || a0 === 0) return IDENTITY;
  return { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 };
}

function peak(frequency: number, gainDb: number, q: number, sampleRate: number): Biquad {
  if (gainDb === 0) return IDENTITY;
  const a = Math.pow(10, gainDb / 40);
  const omega = (2 * Math.PI * frequency) / sampleRate;
  const alpha = Math.sin(omega) / (2 * q);
  const cosine = Math.cos(omega);
  return normalize(
    1 + alpha * a,
    -2 * cosine,
    1 - alpha * a,
    1 + alpha / a,
    -2 * cosine,
    1 - alpha / a
  );
}

function shelf(frequency: number, gainDb: number, sampleRate: number, high: boolean): Biquad {
  if (gainDb === 0) return IDENTITY;
  const a = Math.pow(10, gainDb / 40);
  const omega = (2 * Math.PI * frequency) / sampleRate;
  const cosine = Math.cos(omega);
  const alpha = Math.sin(omega) / Math.SQRT2;
  const term = 2 * Math.sqrt(a) * alpha;
  if (high) {
    return normalize(
      a * ((a + 1) + (a - 1) * cosine + term),
      -2 * a * ((a - 1) + (a + 1) * cosine),
      a * ((a + 1) + (a - 1) * cosine - term),
      (a + 1) - (a - 1) * cosine + term,
      2 * ((a - 1) - (a + 1) * cosine),
      (a + 1) - (a - 1) * cosine - term
    );
  }
  return normalize(
    a * ((a + 1) - (a - 1) * cosine + term),
    2 * a * ((a - 1) - (a + 1) * cosine),
    a * ((a + 1) - (a - 1) * cosine - term),
    (a + 1) + (a - 1) * cosine + term,
    -2 * ((a - 1) + (a + 1) * cosine),
    (a + 1) + (a - 1) * cosine - term
  );
}

function magnitude(coefficients: Biquad, frequency: number, sampleRate: number): number {
  const omega = (2 * Math.PI * frequency) / sampleRate;
  const c1 = Math.cos(omega);
  const s1 = -Math.sin(omega);
  const c2 = Math.cos(2 * omega);
  const s2 = -Math.sin(2 * omega);
  const numeratorReal = coefficients.b0 + coefficients.b1 * c1 + coefficients.b2 * c2;
  const numeratorImaginary = coefficients.b1 * s1 + coefficients.b2 * s2;
  const denominatorReal = 1 + coefficients.a1 * c1 + coefficients.a2 * c2;
  const denominatorImaginary = coefficients.a1 * s1 + coefficients.a2 * s2;
  const denominator = denominatorReal * denominatorReal + denominatorImaginary * denominatorImaginary;
  if (!Number.isFinite(denominator) || denominator <= 0) return 1;
  return Math.sqrt(
    (numeratorReal * numeratorReal + numeratorImaginary * numeratorImaginary) / denominator
  );
}

export function createEqResponseEvaluator(
  settings: VstEqSettings,
  sampleRate: number
): (frequency: number) => number {
  if (!settings.enabled) return () => 0;
  const safeRate = Number.isFinite(sampleRate) && sampleRate >= 1000 ? sampleRate : 48_000;
  const guard = Math.max(safeRate * 0.45, 40);
  const filters: [Biquad, Biquad, Biquad] = [
    shelf(
      finiteClamp(settings.lowShelf.frequencyHz, 120, 40, Math.min(500, guard)),
      finiteClamp(settings.lowShelf.gainDb, 0, -18, 18), safeRate, false
    ),
    peak(
      finiteClamp(settings.midPeak.frequencyHz, Math.min(1_000, guard), 100, Math.max(100, Math.min(10_000, guard))),
      finiteClamp(settings.midPeak.gainDb, 0, -18, 18),
      finiteClamp(settings.midPeak.q, 1, 0.2, 10), safeRate
    ),
    shelf(
      finiteClamp(settings.highShelf.frequencyHz, Math.min(8_000, guard), Math.min(2_000, guard), Math.min(16_000, guard)),
      finiteClamp(settings.highShelf.gainDb, 0, -18, 18), safeRate, true
    ),
  ];
  return (frequency: number) => {
    const safeFrequency = finiteClamp(frequency, 0, 0, safeRate * 0.5);
    const response =
      magnitude(filters[0], safeFrequency, safeRate) *
      magnitude(filters[1], safeFrequency, safeRate) *
      magnitude(filters[2], safeFrequency, safeRate);
    const db = 20 * Math.log10(Math.max(response, Number.EPSILON));
    return Number.isFinite(db) ? db : 0;
  };
}

export function eqResponseDb(settings: VstEqSettings, frequency: number, sampleRate: number): number {
  return createEqResponseEvaluator(settings, sampleRate)(frequency);
}
