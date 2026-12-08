import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { RotateCcw } from "lucide-react";
import { useConfirmAction } from "../../components/ui/useConfirmAction";
import type { VstEqSettings } from "../../api-types";
import { Button } from "../../components/ui/Button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "../../components/ui/dialog";
import { Input } from "../../components/ui/Input";
import { DraftNumberInput } from "../../components/ui/DraftedInput";
import { Label } from "../../components/ui/Label";
import { Switch } from "../../components/ui/Switch";
import type { TranslateFn } from "./shared";
import { EQ_RANGES, createEqResponseEvaluator, frequencyToSlider, sliderToFrequency } from "./eq";

type Props = {
  open: boolean;
  pluginName: string;
  settings: VstEqSettings;
  sampleRate: number;
  t: TranslateFn;
  onOpenChange: (open: boolean) => void;
  onChange: (settings: VstEqSettings) => void;
  onLiveChange?: (settings: VstEqSettings) => void;
  onReset: () => void;
};

type Range = { min: number; max: number; step: number };

function clamp(value: number, range: Range): number {
  return Math.min(range.max, Math.max(range.min, value));
}

function FrequencyControl({
  id,
  band,
  label,
  value,
  range,
  unit,
  onLiveChange,
  onCommitValue,
  onCommitDrag,
}: {
  id: string;
  band: string;
  label: string;
  value: number;
  range: Range;
  unit: string;
  onLiveChange: (value: number) => void;
  onCommitValue: (value: number) => void;
  onCommitDrag: () => void;
}) {
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-3">
        <Label htmlFor={`${id}-range`}>{label}</Label>
        <div className="flex items-center gap-1">
          <DraftNumberInput
            id={`${id}-number`}
            min={range.min}
            max={range.max}
            step={range.step}
            value={value}
            onCommit={(raw) => {
              if (raw.trim() === "") return;
              const next = Number(raw);
              if (Number.isFinite(next)) onCommitValue(clamp(next, range));
            }}
            className="h-8 w-24 px-2 text-right"
            aria-label={`${band} · ${label} (${unit})`}
          />
          <span className="w-8 text-xs text-muted-foreground">{unit}</span>
        </div>
      </div>
      <Input
        id={`${id}-range`}
        type="range"
        min={0}
        max={1_000}
        step={1}
        value={frequencyToSlider(value, range.min, range.max)}
        aria-label={`${band} · ${label}`}
        aria-valuetext={`${value} ${unit}`}
        onChange={(event) => onLiveChange(sliderToFrequency(Number(event.target.value), range.min, range.max))}
        onPointerUp={onCommitDrag}
        onKeyUp={onCommitDrag}
        onBlur={onCommitDrag}
        className="h-7 w-full px-0 py-0"
      />
    </div>
  );
}

function LinearControl({
  id,
  band,
  label,
  value,
  range,
  unit,
  onLiveChange,
  onCommitValue,
  onCommitDrag,
}: {
  id: string;
  band: string;
  label: string;
  value: number;
  range: Range;
  unit: string;
  onLiveChange: (value: number) => void;
  onCommitValue: (value: number) => void;
  onCommitDrag: () => void;
}) {
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-3">
        <Label htmlFor={`${id}-range`}>{label}</Label>
        <div className="flex items-center gap-1">
          <DraftNumberInput
            id={`${id}-number`}
            min={range.min}
            max={range.max}
            step={range.step}
            value={value}
            onCommit={(raw) => {
              if (raw.trim() === "") return;
              const next = Number(raw);
              if (Number.isFinite(next)) onCommitValue(clamp(next, range));
            }}
            className="h-8 w-20 px-2 text-right"
            aria-label={`${band} · ${label} (${unit || "value"})`}
          />
          {unit ? <span className="w-7 text-xs text-muted-foreground">{unit}</span> : null}
        </div>
      </div>
      <Input
        id={`${id}-range`}
        type="range"
        min={range.min}
        max={range.max}
        step={range.step}
        value={value}
        aria-label={`${band} · ${label}`}
        onChange={(event) => onLiveChange(clamp(Number(event.target.value), range))}
        onPointerUp={onCommitDrag}
        onKeyUp={onCommitDrag}
        onBlur={onCommitDrag}
        className="h-7 w-full px-0 py-0"
      />
    </div>
  );
}

const GRAPH_WIDTH = 720;
const GRAPH_HEIGHT = 180;
const GRAPH_PADDING = { left: 38, right: 12, top: 12, bottom: 24 };
const DB_LINES = [-18, -12, -6, 0, 6, 12, 18];

function ResponseGraph({ settings, sampleRate, label }: { settings: VstEqSettings; sampleRate: number; label: string }) {
  const width = GRAPH_WIDTH;
  const height = GRAPH_HEIGHT;
  const padding = GRAPH_PADDING;
  const safeSampleRate = Number.isFinite(sampleRate) && sampleRate >= 1000 ? sampleRate : 48_000;
  const maximumFrequency = Math.max(21, Math.min(20_000, safeSampleRate / 2));
  const frequencies = [20, 50, 100, 200, 500, 1_000, 2_000, 5_000, 10_000, 20_000]
    .filter((frequency) => frequency < maximumFrequency).concat(maximumFrequency);
  const dbLines = DB_LINES;
  const xForFrequency = (frequency: number) =>
    padding.left +
    (Math.log10(frequency / 20) / Math.log10(maximumFrequency / 20)) * (width - padding.left - padding.right);
  const yForDb = (db: number) =>
    padding.top + ((18 - Math.min(18, Math.max(-18, db))) / 36) * (height - padding.top - padding.bottom);
  const responsePath = useMemo(() => {
    const evaluateDb = createEqResponseEvaluator(settings, safeSampleRate);
    const logSpan = Math.log10(maximumFrequency / 20);
    const plotWidth = GRAPH_WIDTH - GRAPH_PADDING.left - GRAPH_PADDING.right;
    const plotHeight = GRAPH_HEIGHT - GRAPH_PADDING.top - GRAPH_PADDING.bottom;
    return Array.from({ length: 160 }, (_, index) => {
      const frequency = 20 * Math.pow(maximumFrequency / 20, index / 159);
      const x = GRAPH_PADDING.left + (Math.log10(frequency / 20) / logSpan) * plotWidth;
      const db = evaluateDb(frequency);
      const y = GRAPH_PADDING.top + ((18 - Math.min(18, Math.max(-18, db))) / 36) * plotHeight;
      return `${index === 0 ? "M" : "L"}${x.toFixed(2)},${y.toFixed(2)}`;
    }).join(" ");
  }, [settings, safeSampleRate, maximumFrequency]);

  return (
    <div role="img" aria-label={label} className="w-full rounded-md border bg-muted/20 p-2">
      <div className="relative h-[10rem]">
        <svg aria-hidden="true" viewBox={`0 0 ${width} ${height}`} preserveAspectRatio="none" className="h-full w-full">
          {dbLines.map(db => <line key={db} x1={padding.left} x2={width - padding.right} y1={yForDb(db)} y2={yForDb(db)} className={db === 0 ? "stroke-input" : "stroke-border"} />)}
          {frequencies.map(frequency => <line key={frequency} x1={xForFrequency(frequency)} x2={xForFrequency(frequency)} y1={padding.top} y2={height - padding.bottom} className="stroke-border" />)}
          <path d={responsePath} fill="none" className="stroke-primary" strokeWidth="2.5" />
        </svg>
        <div aria-hidden="true" className="absolute inset-y-0 left-0 flex w-8 flex-col justify-between pb-5 text-[0.8125rem] tabular-nums text-muted-foreground">
          <span>+18</span><span>0</span><span>−18</span>
        </div>
      </div>
      <div aria-hidden="true" className="relative h-6 text-[0.8125rem] tabular-nums text-muted-foreground">
        {[20, 200, 2000, maximumFrequency].filter((frequency, index, all) => frequency <= maximumFrequency && all.indexOf(frequency) === index).map(frequency => (
          <span key={frequency} className="absolute" style={{ left: `${xForFrequency(frequency) / width * 100}%`, transform: frequency === maximumFrequency ? "translateX(-100%)" : "translateX(-50%)" }}>
            {frequency >= 1000 ? `${frequency / 1000}k` : frequency}
          </span>
        ))}
      </div>
    </div>
  );
}

export function VstEqDialog({
  open,
  pluginName,
  settings,
  sampleRate,
  t,
  onOpenChange,
  onChange,
  onLiveChange,
  onReset,
}: Props) {
  const { confirmAction, confirmation } = useConfirmAction(t);
  const [draft, setDraft] = useState<VstEqSettings | null>(null);
  const draftRef = useRef<VstEqSettings | null>(null);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  const activeSettings = draft ?? settings;

  const commitDraft = useCallback(() => {
    if (draftRef.current === null) return;
    const committed = draftRef.current;
    draftRef.current = null;
    setDraft(null);
    onChangeRef.current(committed);
  }, []);

  const applyLive = useCallback(
    (next: VstEqSettings) => {
      draftRef.current = next;
      setDraft(next);
      onLiveChange?.(next);
    },
    [onLiveChange]
  );

  const commitImmediate = useCallback((next: VstEqSettings) => {
    draftRef.current = null;
    setDraft(null);
    onChangeRef.current(next);
  }, []);

  useEffect(() => {
    draftRef.current = null;
    setDraft(null);
  }, [settings, pluginName]);

  useEffect(() => {
    if (!open) {
      commitDraft();
    }
  }, [open, commitDraft]);

  useEffect(() => () => commitDraft(), [commitDraft]);

  const handleOpenChange = (nextOpen: boolean) => {
    if (!nextOpen) {
      commitDraft();
    }
    onOpenChange(nextOpen);
  };

  const handleReset = () => {
    draftRef.current = null;
    setDraft(null);
    onReset();
  };

  return (
    <>
    {confirmation}
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent className="max-h-[92vh] max-w-4xl overflow-y-auto">
        <DialogHeader>
          <DialogTitle>{t("audio.eq.title")}</DialogTitle>
          <DialogDescription>{t("audio.eq.description", { plugin: pluginName })}</DialogDescription>
        </DialogHeader>

        <div className="flex items-center justify-between rounded-md border p-3">
          <Label htmlFor="eq-enabled" className="flex flex-col gap-1">
            <span>{t("audio.eq.enabled")}</span>
            <span className="text-xs font-normal text-muted-foreground">{t("audio.eq.enabledHint")}</span>
          </Label>
          <Switch
            id="eq-enabled"
            checked={activeSettings.enabled}
            onCheckedChange={(enabled) => commitImmediate({ ...activeSettings, enabled })}
          />
        </div>

        <ResponseGraph settings={activeSettings} sampleRate={sampleRate} label={t("audio.eq.responseGraph")} />

        <div className="grid gap-4 md:grid-cols-3">
          <section className="space-y-4 rounded-md border p-4">
            <h3 className="font-semibold">{t("audio.eq.lowBand")}</h3>
            <FrequencyControl
              id="eq-low-frequency"
              band={t("audio.eq.lowBand")}
              label={t("audio.eq.frequency")}
              value={activeSettings.lowShelf.frequencyHz}
              range={EQ_RANGES.lowFrequency}
              unit={t("units.hz")}
              onLiveChange={(frequencyHz) =>
                applyLive({ ...activeSettings, lowShelf: { ...activeSettings.lowShelf, frequencyHz } })
              }
              onCommitValue={(frequencyHz) =>
                commitImmediate({ ...activeSettings, lowShelf: { ...activeSettings.lowShelf, frequencyHz } })
              }
              onCommitDrag={commitDraft}
            />
            <LinearControl
              id="eq-low-gain"
              band={t("audio.eq.lowBand")}
              label={t("audio.eq.gain")}
              value={activeSettings.lowShelf.gainDb}
              range={EQ_RANGES.gain}
              unit={t("units.db")}
              onLiveChange={(gainDb) =>
                applyLive({ ...activeSettings, lowShelf: { ...activeSettings.lowShelf, gainDb } })
              }
              onCommitValue={(gainDb) =>
                commitImmediate({ ...activeSettings, lowShelf: { ...activeSettings.lowShelf, gainDb } })
              }
              onCommitDrag={commitDraft}
            />
          </section>

          <section className="space-y-4 rounded-md border p-4">
            <h3 className="font-semibold">{t("audio.eq.midBand")}</h3>
            <FrequencyControl
              id="eq-mid-frequency"
              band={t("audio.eq.midBand")}
              label={t("audio.eq.frequency")}
              value={activeSettings.midPeak.frequencyHz}
              range={EQ_RANGES.midFrequency}
              unit={t("units.hz")}
              onLiveChange={(frequencyHz) =>
                applyLive({ ...activeSettings, midPeak: { ...activeSettings.midPeak, frequencyHz } })
              }
              onCommitValue={(frequencyHz) =>
                commitImmediate({ ...activeSettings, midPeak: { ...activeSettings.midPeak, frequencyHz } })
              }
              onCommitDrag={commitDraft}
            />
            <LinearControl
              id="eq-mid-gain"
              band={t("audio.eq.midBand")}
              label={t("audio.eq.gain")}
              value={activeSettings.midPeak.gainDb}
              range={EQ_RANGES.gain}
              unit={t("units.db")}
              onLiveChange={(gainDb) =>
                applyLive({ ...activeSettings, midPeak: { ...activeSettings.midPeak, gainDb } })
              }
              onCommitValue={(gainDb) =>
                commitImmediate({ ...activeSettings, midPeak: { ...activeSettings.midPeak, gainDb } })
              }
              onCommitDrag={commitDraft}
            />
            <LinearControl
              id="eq-mid-q"
              band={t("audio.eq.midBand")}
              label={t("audio.eq.q")}
              value={activeSettings.midPeak.q}
              range={EQ_RANGES.q}
              unit=""
              onLiveChange={(q) =>
                applyLive({ ...activeSettings, midPeak: { ...activeSettings.midPeak, q } })
              }
              onCommitValue={(q) =>
                commitImmediate({ ...activeSettings, midPeak: { ...activeSettings.midPeak, q } })
              }
              onCommitDrag={commitDraft}
            />
          </section>

          <section className="space-y-4 rounded-md border p-4">
            <h3 className="font-semibold">{t("audio.eq.highBand")}</h3>
            <FrequencyControl
              id="eq-high-frequency"
              band={t("audio.eq.highBand")}
              label={t("audio.eq.frequency")}
              value={activeSettings.highShelf.frequencyHz}
              range={EQ_RANGES.highFrequency}
              unit={t("units.hz")}
              onLiveChange={(frequencyHz) =>
                applyLive({ ...activeSettings, highShelf: { ...activeSettings.highShelf, frequencyHz } })
              }
              onCommitValue={(frequencyHz) =>
                commitImmediate({ ...activeSettings, highShelf: { ...activeSettings.highShelf, frequencyHz } })
              }
              onCommitDrag={commitDraft}
            />
            <LinearControl
              id="eq-high-gain"
              band={t("audio.eq.highBand")}
              label={t("audio.eq.gain")}
              value={activeSettings.highShelf.gainDb}
              range={EQ_RANGES.gain}
              unit={t("units.db")}
              onLiveChange={(gainDb) =>
                applyLive({ ...activeSettings, highShelf: { ...activeSettings.highShelf, gainDb } })
              }
              onCommitValue={(gainDb) =>
                commitImmediate({ ...activeSettings, highShelf: { ...activeSettings.highShelf, gainDb } })
              }
              onCommitDrag={commitDraft}
            />
          </section>
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => confirmAction(t("audio.eq.reset"), handleReset)}>
            <RotateCcw className="mr-2 h-4 w-4" />
            {t("audio.eq.reset")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
    </>
  );
}
