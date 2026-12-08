import { useEffect, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";
import type { LogEntry, RuntimeMetrics, RuntimeStatus } from "../../api";

type RuntimeEventsOptions = {
  appendLog: (entry: LogEntry) => void;
  setMetrics: (metrics: RuntimeMetrics) => void;
  setStatus?: React.Dispatch<React.SetStateAction<RuntimeStatus | null>>;
  developerMode?: boolean;
  t: (key: string, vars?: Record<string, string | number>) => string;
};

export function useRuntimeEvents({ appendLog, setMetrics, setStatus, developerMode = false, t }: RuntimeEventsOptions) {
  const developerModeRef = useRef(developerMode);
  developerModeRef.current = developerMode;
  const tRef = useRef(t);
  tRef.current = t;
  const lastAudioHealth = useRef<{
    xruns: number | null;
    midiDrops: number | null;
    lockMisses: number | null;
    emergencyResets: number | null;
    callbackOverBudget: number | null;
  }>({
    xruns: null,
    midiDrops: null,
    lockMisses: null,
    emergencyResets: null,
    callbackOverBudget: null,
  });
  const lastDropoutToastMs = useRef(0);

  useEffect(() => {
    let disposed = false;
    const subscriptions = new Set<() => void>();

    const register = (unlisten: () => void) => {
      if (disposed) {
        unlisten();
      } else {
        subscriptions.add(unlisten);
      }
    };

    const subscribeLog = listen<LogEntry>("log:entry", (event) => {
      if (!disposed) appendLog(event.payload);
    });

    const subscribeMetrics = listen<RuntimeMetrics>("runtime:metrics", (event) => {
      if (disposed) return;
      const payload = event.payload;
      setMetrics(payload);

      if (payload.vstWorkerState && setStatus) {
        setStatus((prev) =>
          prev && prev.vstWorkerState !== "disabled" && prev.vstWorkerState !== payload.vstWorkerState
            ? {
                ...prev,
                vstWorkerState: payload.vstWorkerState,
                audioRunning: payload.vstWorkerState === "ready",
              }
            : prev
        );
      }

      const current = {
        xruns: payload.audioXruns ?? null,
        midiDrops: payload.audioMidiDrops ?? null,
        lockMisses: payload.audioLockMisses ?? null,
        emergencyResets: payload.audioEmergencyResets ?? null,
        callbackOverBudget: payload.audioCallbackOverBudgetCount ?? null,
      };
      const previous = lastAudioHealth.current;
      lastAudioHealth.current = current;

      const deltas = {
        xruns: positiveDelta(previous.xruns, current.xruns),
        midiDrops: positiveDelta(previous.midiDrops, current.midiDrops),
        lockMisses: positiveDelta(previous.lockMisses, current.lockMisses),
        emergencyResets: positiveDelta(previous.emergencyResets, current.emergencyResets),
        deadlines: positiveDelta(previous.callbackOverBudget, current.callbackOverBudget),
      };
      const increment =
        deltas.xruns + deltas.midiDrops + deltas.lockMisses + deltas.emergencyResets + deltas.deadlines;
      if (increment === 0) {
        return;
      }
      const now = Date.now();
      if (now - lastDropoutToastMs.current < 4000) {
        return;
      }
      lastDropoutToastMs.current = now;
      toast.error(
        developerModeRef.current ? tRef.current("toasts.audio.dropouts", {
          count: increment,
          xruns: deltas.xruns,
          deadlines: deltas.deadlines,
          lockMisses: deltas.lockMisses,
          midiDrops: deltas.midiDrops,
          resets: deltas.emergencyResets,
        }) : tRef.current("toasts.audio.dropoutsNormal")
      );
    });

    void subscribeLog.then(register).catch((err) => {
      console.error("Failed to subscribe to log:entry", err);
    });
    void subscribeMetrics.then(register).catch((err) => {
      console.error("Failed to subscribe to runtime:metrics", err);
    });

    return () => {
      disposed = true;
      subscriptions.forEach((unlisten) => unlisten());
      subscriptions.clear();
    };
  }, [appendLog, setMetrics, setStatus]);
}

function positiveDelta(previous: number | null, current: number | null) {
  if (previous === null || current === null || current <= previous) {
    return 0;
  }
  return current - previous;
}
