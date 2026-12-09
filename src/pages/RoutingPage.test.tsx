import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AppConfig, RuntimeStatus } from "../api-types";
import { RTP_VIRTUAL_INPUT } from "../constants";
import RoutingPage from "./RoutingPage";

const mocks = vi.hoisted(() => ({
  updateConfig: vi.fn(),
  refreshLists: vi.fn(),
  setMasterGain: vi.fn(),
  panicMidi: vi.fn(),
  sendTestMidi: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
  toastWarning: vi.fn(),
  config: null as AppConfig | null,
  status: null as RuntimeStatus | null,
}));

vi.mock("../providers/BridgeProvider", () => {
  const getBridge = () => ({
    config: mocks.config,
    status: mocks.status,
    updateConfig: mocks.updateConfig,
    refreshLists: mocks.refreshLists,
    midiInputs: [RTP_VIRTUAL_INPUT, "USB MIDI"],
    midiOutputs: ["Synth Out"],
  });
  return { useBridge: getBridge, useBridgeCore: getBridge };
});

vi.mock("../providers/LanguageProvider", () => ({
  useI18n: () => ({ t: (key: string) => key }),
}));

vi.mock("../api", () => ({
  panicMidi: mocks.panicMidi,
  sendTestMidi: mocks.sendTestMidi,
  setMasterGain: mocks.setMasterGain,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => undefined),
}));

vi.mock("sonner", () => ({
  toast: {
    error: mocks.toastError,
    success: mocks.toastSuccess,
    warning: mocks.toastWarning,
  },
}));

function makeConfig(overrides: Partial<AppConfig> = {}): AppConfig {
  return {
    version: 4,
    midi: {
      inputDevice: RTP_VIRTUAL_INPUT,
      outputDevice: "Synth Out",
      channelFilter: 2,
      thruEnabled: false,
      hotplug: true,
      routingProfiles: [],
      routingAssignments: [],
      ...overrides.midi,
    },
    osc: {
      inputEnabled: false,
      listenIp: "127.0.0.1",
      listenPort: 9001,
      enabled: false,
      targetIp: "127.0.0.1",
      targetPort: 9000,
      logMessages: false,
    },
    rtp: {
      enabled: true,
      thruEnabled: false,
      sessionName: "OSCMidi",
      port: 5004,
      remoteEnabled: false,
      remotes: [],
      logMessages: false,
      ...overrides.rtp,
    },
    audio: {
      enabled: true,
      sampleRate: 48_000,
      bufferSize: 512,
      gainDb: -6,
      limiterEnabled: true,
      vstScanPaths: [],
      vstEqByPlugin: {},
      ...overrides.audio,
    },
    ui: {
      theme: "dark",
      themePalette: "default",
      cornerRadius: 8,
      autoStart: false,
      developerMode: false,
    },
    logging: {
      enabled: true,
      verbose: false,
      logAllToFile: false,
    },
  };
}

describe("RoutingPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.updateConfig.mockResolvedValue(undefined);
    mocks.setMasterGain.mockResolvedValue(undefined);
    mocks.config = makeConfig();
    mocks.status = { running: true, audioRunning: true } as RuntimeStatus;
  });

  it("clears rtp.enabled and syncs master gain to 0 dB on reset when audio is running", async () => {
    render(<RoutingPage />);

    fireEvent.click(screen.getByRole("button", { name: "ui.resetRouting" }));
    const dialog = screen.getByRole("dialog");
    await act(async () => {
      fireEvent.click(dialog.querySelector("button:last-of-type")!);
    });

    expect(mocks.setMasterGain).toHaveBeenCalledWith(0);
    expect(mocks.updateConfig).toHaveBeenCalledWith({
      midi: {
        inputDevice: null,
        outputDevice: null,
        channelFilter: null,
        thruEnabled: true,
      },
      rtp: {
        enabled: false,
      },
      audio: {
        gainDb: 0,
      },
    });
  });

  it("reads latest profiles and assignments refs across consecutive mutations before re-render", () => {
    mocks.config = makeConfig({
      midi: {
        thruEnabled: false,
        hotplug: true,
        routingProfiles: [
          {
            id: "p1",
            name: "Profile 1",
            enabled: true,
            channelFilter: null,
            noteMin: null,
            noteMax: null,
            ccMap: [],
            programMap: [],
          },
        ],
        routingAssignments: [],
      },
    });

    render(<RoutingPage />);

    act(() => {
      fireEvent.change(screen.getByLabelText("ui.profileName"), { target: { value: "Renamed" } });
      fireEvent.click(screen.getByRole("switch", { name: "ui.profileEnabled" }));
      fireEvent.click(screen.getByRole("button", { name: "routing.addAssignment" }));
    });

    expect(mocks.updateConfig).toHaveBeenNthCalledWith(1, {
      midi: {
        routingProfiles: [expect.objectContaining({ id: "p1", name: "Renamed", enabled: true })],
      },
    });
    expect(mocks.updateConfig).toHaveBeenNthCalledWith(2, {
      midi: {
        routingProfiles: [expect.objectContaining({ id: "p1", name: "Renamed", enabled: false })],
      },
    });
    expect(mocks.updateConfig).toHaveBeenNthCalledWith(3, {
      midi: {
        routingAssignments: [{ source: "RTP:OSCMidi", profileId: "p1" }],
      },
    });
  });
});
