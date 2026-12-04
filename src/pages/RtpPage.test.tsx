import { act, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { listen } from "@tauri-apps/api/event";
import type { AppConfig, RtpParticipantInfo, RtpSessionInfo } from "../api-types";
import RtpPage from "./RtpPage";

const mocks = vi.hoisted(() => ({
  callbacks: new Map<string, (event: { payload: unknown }) => void>(),
  getParticipants: vi.fn(),
  refreshSessions: vi.fn(),
  bridgeConfig: null as AppConfig | null,
  t: (key: string) => key,
}));
vi.mock("../providers/BridgeProvider", () => ({ useBridge: () => ({
  config: mocks.bridgeConfig, status: { rtpActive: true }, updateConfig: vi.fn(), saveConfig: vi.fn(),
}) }));
vi.mock("../providers/LanguageProvider", () => ({ useI18n: () => ({ t: mocks.t }) }));
vi.mock("../api", () => ({ getRtpParticipants: mocks.getParticipants, refreshRtpSessions: mocks.refreshSessions }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async (name, callback) => {
  mocks.callbacks.set(name, callback);
  return () => mocks.callbacks.delete(name);
}) }));
vi.mock("sonner", () => ({ toast: { error: vi.fn(), success: vi.fn() } }));

const existing = [{ name: "Existing keyboard", addr: "192.168.1.2:5004" }];
beforeEach(() => {
  vi.clearAllMocks();
  mocks.callbacks.clear();
  mocks.bridgeConfig = null;
  mocks.getParticipants.mockResolvedValue(existing);
  mocks.refreshSessions.mockResolvedValue([]);
});

it("loads existing participants on opening the RTP page and returning after navigation", async () => {
  const first = render(<RtpPage />);
  await waitFor(() => expect(screen.getByText("Existing keyboard")).toBeTruthy());
  first.unmount();
  render(<RtpPage />);
  await waitFor(() => expect(screen.getByText("Existing keyboard")).toBeTruthy());
  expect(mocks.getParticipants).toHaveBeenCalledTimes(2);
});

it("preserves a newer participant event when an older snapshot returns later", async () => {
  let resolveSnapshot!: (participants: RtpParticipantInfo[]) => void;
  mocks.getParticipants.mockImplementationOnce(() => new Promise<RtpParticipantInfo[]>((resolve) => { resolveSnapshot = resolve; }));
  render(<RtpPage />);
  await waitFor(() => expect(mocks.getParticipants).toHaveBeenCalledOnce());
  act(() => mocks.callbacks.get("rtp:participants")!({ payload: [{ name: "New keyboard", addr: "192.168.1.3:5004" }] }));
  await act(async () => { resolveSnapshot(existing); });
  expect(screen.getByText("New keyboard")).toBeTruthy();
  expect(screen.queryByText("Existing keyboard")).toBeNull();
});

it("cleans up its subscriptions and ignores a snapshot completing after navigation", async () => {
  let resolveSnapshot!: (participants: RtpParticipantInfo[]) => void;
  mocks.getParticipants.mockImplementationOnce(() => new Promise<RtpParticipantInfo[]>((resolve) => { resolveSnapshot = resolve; }));
  const page = render(<RtpPage />);
  await waitFor(() => expect(mocks.getParticipants).toHaveBeenCalledOnce());
  page.unmount();
  expect(mocks.callbacks.size).toBe(0);
  await act(async () => { resolveSnapshot(existing); });
  expect(screen.queryByText("Existing keyboard")).toBeNull();
});

it("unsubscribes listeners that finish registering after the page has unmounted", async () => {
  let finishSessions!: (unlisten: () => void) => void;
  let finishParticipants!: (unlisten: () => void) => void;
  vi.mocked(listen)
    .mockImplementationOnce(() => new Promise((resolve) => { finishSessions = resolve; }))
    .mockImplementationOnce(() => new Promise((resolve) => { finishParticipants = resolve; }));
  const sessionsCleanup = vi.fn();
  const participantsCleanup = vi.fn();
  const page = render(<RtpPage />);
  page.unmount();
  await act(async () => {
    finishSessions(sessionsCleanup);
    finishParticipants(participantsCleanup);
  });
  expect(sessionsCleanup).toHaveBeenCalledOnce();
  expect(participantsCleanup).toHaveBeenCalledOnce();
  expect(mocks.getParticipants).not.toHaveBeenCalled();
});

it("applies returned RTP sessions and clears discovering state even if rtp:sessions event was missed", async () => {
  const discovered: RtpSessionInfo[] = [{ name: "Stage Piano", host: "192.168.1.40", port: 5004, addresses: ["192.168.1.40"] }];
  mocks.bridgeConfig = { rtp: { enabled: true, remoteEnabled: true, remotes: [], sessionName: "OSCMidi", port: 5004, thruEnabled: false, logMessages: false }, midi: { inputDevice: null } } as unknown as AppConfig;
  mocks.refreshSessions.mockResolvedValue(discovered);
  render(<RtpPage />);
  await waitFor(() => expect(screen.getByText("Stage Piano")).toBeTruthy());
  const refreshButton = screen.getByRole("button", { name: "common.refresh" }) as HTMLButtonElement;
  await waitFor(() => expect(refreshButton.disabled).toBe(false));
});
