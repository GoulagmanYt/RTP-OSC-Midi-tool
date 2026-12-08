import { useEffect, useState } from "react";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "../../components/ui/dialog";
import { Button } from "../../components/ui/Button";
import { Input } from "../../components/ui/Input";
import type { VstParameter } from "../../api-types";
import type { TranslateFn } from "./shared";

const PARAMETER_WINDOW_STEP = 100;

type Props = {
  open: boolean;
  params: VstParameter[];
  loading: boolean;
  t: TranslateFn;
  onOpenChange: (open: boolean) => void;
  onParamChange: (index: number, value: number) => void | Promise<void>;
};

export function VstParametersDialog({ open, params, loading, t, onOpenChange, onParamChange }: Props) {
  const [visibleCount, setVisibleCount] = useState(PARAMETER_WINDOW_STEP);
  const firstParam = params[0];
  const lastParam = params[params.length - 1];
  const catalogSignature = `${params.length}:${firstParam?.id ?? ""}:${firstParam?.index ?? ""}:${lastParam?.id ?? ""}:${lastParam?.index ?? ""}`;

  useEffect(() => {
    setVisibleCount(PARAMETER_WINDOW_STEP);
  }, [open, catalogSignature]);

  const visibleParams = params.length > visibleCount ? params.slice(0, visibleCount) : params;
  const hasMore = visibleParams.length < params.length;

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-2xl">
        <DialogHeader>
          <DialogTitle>{t("audio.vst3Parameters")}</DialogTitle>
          <DialogDescription>{t("audio.vst3Description")}</DialogDescription>
        </DialogHeader>
        <div className="max-h-[60vh] space-y-4 overflow-y-auto pr-2">
          {loading ? <p className="text-sm text-muted-foreground">{t("audio.loadingParameters")}</p> : null}
          {!loading && params.length === 0 ? <p className="text-sm text-muted-foreground">{t("audio.noParameters")}</p> : null}
          {!loading
            ? visibleParams.map((param) => {
                const min = Number.isFinite(param.min) ? param.min : 0;
                const max = Number.isFinite(param.max) ? param.max : 1;
                const value = Number.isFinite(param.value) ? Math.min(1, Math.max(0, param.value)) : 0;
                const range = max - min;
                const displayValue = range !== 0 ? min + value * range : value;
                return (
                  <div key={param.index} className="space-y-1">
                    <div className="flex items-center justify-between text-sm">
                      <span className="font-medium">{param.name}</span>
                      <span className="text-muted-foreground">
                        {displayValue.toFixed(3)} {param.unit}
                      </span>
                    </div>
                    <Input
                      type="range"
                      aria-label={param.name}
                      aria-valuetext={`${displayValue.toFixed(3)} ${param.unit}`}
                      min={0}
                      max={1}
                      step={0.001}
                      value={value}
                      onChange={(e) => onParamChange(param.index, Number(e.target.value))}
                      className="w-full"
                    />
                  </div>
                );
              })
            : null}
          {!loading && hasMore ? (
            <div className="flex justify-center pt-2">
              <Button
                variant="outline"
                size="sm"
                onClick={() => setVisibleCount((prev) => prev + PARAMETER_WINDOW_STEP)}
              >
                {t("common.loading")} ({visibleParams.length}/{params.length})
              </Button>
            </div>
          ) : null}
        </div>
      </DialogContent>
    </Dialog>
  );
}
