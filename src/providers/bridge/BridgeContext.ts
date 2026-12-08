import { createContext, useContext, useMemo } from "react";
import type * as api from "../../api";

export interface BridgeCoreContextType {
  config: api.AppConfig | null;
  status: api.RuntimeStatus | null;
  audioBackends: string[];
  audioDevices: api.AudioDeviceEntry[];
  midiInputs: string[];
  midiOutputs: string[];
  isLoading: boolean;
  bridgeTransition: "starting" | "stopping" | null;
  saveState?: "saving" | "saved" | "error";
  initializationError: string | null;
  preflight: api.PreflightReport | null;
  refreshStatus: () => Promise<void>;
  updateConfig: (patch: api.DeepPartial<api.AppConfig>) => Promise<void>;
  saveConfig: () => Promise<void>;
  toggleBridge: () => Promise<void>;
  clearLogs: () => void;
  refreshAudioDevices: (backend?: string | null) => Promise<void>;
  refreshLists: () => Promise<void>;
  runPreflight: () => Promise<api.PreflightReport | null>;
  reloadConfig: (accepted?: api.AppConfig) => Promise<void>;
}

export interface BridgeContextType extends BridgeCoreContextType {
  metrics: api.RuntimeMetrics | null;
  logs: api.BufferedLogEntry[];
}

export const BridgeCoreContext = createContext<BridgeCoreContextType | undefined>(undefined);
export const BridgeMetricsContext = createContext<api.RuntimeMetrics | null | undefined>(undefined);
export const BridgeLogsContext = createContext<api.BufferedLogEntry[] | undefined>(undefined);

export function useBridgeCore(): BridgeCoreContextType {
  const context = useContext(BridgeCoreContext);
  if (context === undefined) {
    throw new Error("useBridgeCore must be used within a BridgeProvider");
  }
  return context;
}

export function useBridgeMetrics(): api.RuntimeMetrics | null {
  const context = useContext(BridgeMetricsContext);
  if (context === undefined) {
    throw new Error("useBridgeMetrics must be used within a BridgeProvider");
  }
  return context;
}

export function useBridgeLogs(): api.BufferedLogEntry[] {
  const context = useContext(BridgeLogsContext);
  if (context === undefined) {
    throw new Error("useBridgeLogs must be used within a BridgeProvider");
  }
  return context;
}

export function useBridge(): BridgeContextType {
  const core = useContext(BridgeCoreContext);
  const metrics = useContext(BridgeMetricsContext);
  const logs = useContext(BridgeLogsContext);
  if (core === undefined || metrics === undefined || logs === undefined) {
    throw new Error("useBridge must be used within a BridgeProvider");
  }
  return useMemo(() => ({ ...core, metrics, logs }), [core, metrics, logs]);
}
