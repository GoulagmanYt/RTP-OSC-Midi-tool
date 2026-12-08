import { act, render, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { AppConfig, LogEntry, RuntimeMetrics, RuntimeStatus } from "../api-types";
import { BridgeProvider, useBridge, useBridgeCore, useBridgeLogs, useBridgeMetrics } from "./BridgeProvider";

const mocks = vi.hoisted(() => ({
  getConfig: vi.fn(),
  getStatus: vi.fn(),
  saveConfig: vi.fn(),
  listeners: new Map<string, (event: { payload: unknown }) => void>(),
}));
vi.mock("../api", () => ({
  getConfig: mocks.getConfig, getStatus: mocks.getStatus, saveConfig: mocks.saveConfig,
  listMidiInputs: vi.fn(async () => []), listMidiOutputs: vi.fn(async () => []),
  listAudioBackends: vi.fn(async () => []), preflightCheck: vi.fn(async () => null),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (eventName: string, handler: (event: { payload: unknown }) => void) => {
    mocks.listeners.set(eventName, handler);
    return () => { mocks.listeners.delete(eventName); };
  }),
}));
vi.mock("./LanguageProvider", () => {
  const t = (key: string) => key;
  return { useI18n: () => ({ t }) };
});
vi.mock("sonner", () => ({ toast: { error: vi.fn() } }));

beforeEach(() => { vi.useFakeTimers(); vi.clearAllMocks(); mocks.listeners.clear(); });
afterEach(() => { vi.useRealTimers(); });

it("refreshes actual RTP status after an automatic or explicit accepted save", async () => {
  const initial = { audio: {}, ui: { autoStart: false }, rtp: { enabled: true, port: 5004 } } as AppConfig;
  let nativeStatus = { running: false, rtpActive: true, rtpBoundPort: 5004 } as RuntimeStatus;
  mocks.getConfig.mockResolvedValue(initial);
  mocks.getStatus.mockImplementation(async () => nativeStatus);
  mocks.saveConfig.mockImplementation(async (config: AppConfig) => {
    nativeStatus = { ...nativeStatus, rtpActive: config.rtp.enabled, rtpBoundPort: config.rtp.enabled ? config.rtp.port : null };
    return true;
  });
  const { result } = renderHook(() => useBridge(), { wrapper: BridgeProvider });
  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(result.current.status?.rtpActive).toBe(true);
  await act(async () => { await result.current.updateConfig({ rtp: { enabled: false } }); });
  await act(async () => { await vi.advanceTimersByTimeAsync(350); });
  expect(result.current.status?.rtpActive).toBe(false);
  expect(result.current.status?.rtpBoundPort).toBeNull();
  await act(async () => { await result.current.updateConfig({ rtp: { enabled: true, port: 5010 } }); });
  await act(async () => { await result.current.saveConfig(); });
  expect(result.current.status?.rtpActive).toBe(true);
  expect(result.current.status?.rtpBoundPort).toBe(5010);
});

it("does not re-render useBridgeCore consumers when high-frequency metrics or logs update", async () => {
  const initial = { audio: {}, ui: { autoStart: false, developerMode: true }, rtp: { enabled: false, port: 5004 } } as AppConfig;
  mocks.getConfig.mockResolvedValue(initial);
  mocks.getStatus.mockResolvedValue({ running: true, audioRunning: true, vstWorkerState: "ready" } as RuntimeStatus);

  let coreRenders = 0;
  let metricsRenders = 0;
  let logsRenders = 0;
  let coreLoading = true;

  function CoreConsumer() {
    const core = useBridgeCore();
    coreLoading = core.isLoading;
    coreRenders += 1;
    return null;
  }
  function MetricsConsumer() {
    useBridgeMetrics();
    metricsRenders += 1;
    return null;
  }
  function LogsConsumer() {
    useBridgeLogs();
    logsRenders += 1;
    return null;
  }

  render(
    <BridgeProvider>
      <CoreConsumer />
      <MetricsConsumer />
      <LogsConsumer />
    </BridgeProvider>
  );

  await act(async () => { await vi.advanceTimersByTimeAsync(0); });
  expect(coreLoading).toBe(false);
  const baselineCore = coreRenders;
  const baselineMetrics = metricsRenders;
  const baselineLogs = logsRenders;

  await act(async () => {
    mocks.listeners.get("runtime:metrics")?.({
      payload: {
        midiMessagesPerSec: 42,
        oscMessagesPerSec: 12,
        bridgeQueueDepth: 0,
        bridgeQueueMaxDepth: 1,
        bridgeMessagesIn: 100,
        bridgeMessagesOut: 100,
        bridgeMessagesDropped: 0,
        rtpMidiDrops: 0,
        reliablePlaybackMessagesIn: 0,
        reliablePlaybackMessagesOut: 0,
        reliablePlaybackDropped: 0,
        reliablePlaybackMaxLateUs: 0,
        vstWorkerState: "ready",
      } satisfies RuntimeMetrics,
    });
    mocks.listeners.get("log:entry")?.({
      payload: { timestamp: "12:00:00", level: "info", message: "hello" } satisfies LogEntry,
    });
    await vi.advanceTimersByTimeAsync(20);
  });

  expect(coreRenders).toBe(baselineCore);
  expect(metricsRenders).toBeGreaterThan(baselineMetrics);
  expect(logsRenders).toBeGreaterThan(baselineLogs);
});
