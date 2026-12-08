import { invokeCommand } from "./api-client";
import { initialAppearance, rememberAppearance } from "./appearance-preference";
import { normalizeDeveloperConfig } from "./developer-mode";
import { persistConfigReplacement, persistConfigSave, persistConfigSerially, waitForPendingConfigSaves } from "./config-persistence";
import type {
  AppConfig,
  AudioDeviceEntry,
  AppPaths,
  PreflightReport,
  RtpSessionInfo,
  RtpParticipantInfo,
  RuntimeStatus,
  StressTestMode,
  StressTestResult,
  VstParameter,
  VstEqSettings,
  VstPluginEntry,
} from "./api-types";

export { CommandFailure } from "./api-errors";
export type * from "./api-types";

export async function getConfig(): Promise<AppConfig> {
  const config = normalizeDeveloperConfig(await invokeCommand<AppConfig>("get_config"));
  const palette = initialAppearance(config.ui?.themePalette);
  return palette === config.ui?.themePalette ? config : { ...config, ui: { ...config.ui, themePalette: palette } };
}

export async function saveConfig(config: AppConfig, shouldSave?: () => boolean): Promise<boolean> {
  const saved = await persistConfigSave(normalizeDeveloperConfig(config), (next) => invokeCommand<void>("save_config", { config: next }), shouldSave);
  if (saved) rememberAppearance(config.ui?.themePalette);
  return saved;
}

export async function listMidiInputs(): Promise<string[]> {
  return invokeCommand("list_midi_inputs");
}

export async function listMidiOutputs(): Promise<string[]> {
  return invokeCommand("list_midi_outputs");
}

export async function startBridge(config: AppConfig): Promise<RuntimeStatus> {
  return persistConfigSerially(normalizeDeveloperConfig(config), (next) => invokeCommand<RuntimeStatus>("start_bridge", { config: next }));
}

export async function stopBridge(): Promise<void> {
  return invokeCommand("stop_bridge");
}

export async function panicMidi(): Promise<void> {
  return invokeCommand("panic_midi");
}

export async function getStatus(): Promise<RuntimeStatus> {
  return invokeCommand("get_status");
}

export async function refreshRtpSessions(): Promise<RtpSessionInfo[]> {
  return invokeCommand("refresh_rtp_sessions");
}

export async function getRtpParticipants(): Promise<RtpParticipantInfo[]> {
  return invokeCommand("get_rtp_participants");
}

export async function resetConfigDefaults(): Promise<AppConfig> {
  return persistConfigReplacement(async () => {
    const config = normalizeDeveloperConfig(await invokeCommand<AppConfig>("reset_config_defaults"));
    rememberAppearance("system");
    return { ...config, ui: { ...config.ui, themePalette: "system" } };
  });
}

export async function restartRtp(): Promise<RuntimeStatus> {
  return invokeCommand("restart_rtp");
}

export async function listAudioBackends(): Promise<string[]> {
  return invokeCommand("list_audio_backends");
}

export async function listAudioDevices(backend?: string | null): Promise<AudioDeviceEntry[]> {
  return invokeCommand("list_audio_devices", { backend });
}

export async function listVstPlugins(): Promise<VstPluginEntry[]> {
  return invokeCommand("list_vst_plugins");
}

export async function refreshVstPlugins(): Promise<VstPluginEntry[]> {
  await waitForPendingConfigSaves();
  return invokeCommand("refresh_vst_plugins");
}

export async function retestVstPlugin(id: string): Promise<VstPluginEntry> {
  return invokeCommand("retest_vst_plugin", { id });
}

export async function openVstFolder(id: string): Promise<void> {
  return invokeCommand("open_vst_folder", { id });
}

export async function listVstParameters(): Promise<VstParameter[]> {
  return invokeCommand("list_vst_parameters");
}

export async function setVstParameter(index: number, value: number): Promise<void> {
  return invokeCommand("set_vst_parameter", { index, value });
}

export async function openVstUi(): Promise<void> {
  return invokeCommand("open_vst_ui");
}

export async function closeVstUi(): Promise<void> {
  return invokeCommand("close_vst_ui");
}

export async function setMasterGain(gainDb: number): Promise<void> {
  return invokeCommand("set_master_gain", { gainDb });
}

export async function setAudioLimiter(enabled: boolean): Promise<void> {
  return invokeCommand("set_audio_limiter", { enabled });
}

export async function setVstEq(settings: VstEqSettings): Promise<void> {
  return invokeCommand("set_vst_eq", { settings });
}

export async function pingAudio(): Promise<void> {
  return invokeCommand("ping_audio");
}

export async function reloadVst(): Promise<RuntimeStatus> {
  return invokeCommand("reload_vst");
}

export async function preflightCheck(config?: AppConfig): Promise<PreflightReport> {
  return invokeCommand("preflight_check", { config });
}

export async function exportConfig(path: string): Promise<void> {
  return invokeCommand("export_config", { path });
}

export async function exportDiagnostics(path: string): Promise<void> {
  return invokeCommand("export_diagnostics", { path });
}

export async function importConfig(path: string): Promise<AppConfig> {
  return persistConfigReplacement(async () => {
    const imported = await invokeCommand<AppConfig>("import_config", { path });
    const config = normalizeDeveloperConfig(imported);
    if (config !== imported) await invokeCommand<void>("save_config", { config });
    rememberAppearance(config.ui?.themePalette ?? "system");
    return config;
  });
}

export async function getAppPaths(): Promise<AppPaths> {
  return invokeCommand("get_app_paths");
}

export async function openAppDir(target: "config" | "logs"): Promise<void> {
  return invokeCommand("open_app_dir", { target });
}

export async function clearLogFile(): Promise<void> {
  return invokeCommand("clear_log_file");
}

export async function sendTestMidi(payload: {
  kind: "note" | "cc";
  channel: number;
  note: number;
  velocity: number;
  cc: number;
  value: number;
}): Promise<void> {
  return invokeCommand("send_test_midi", payload);
}

export async function runAutomatedStressTest(
  rate: number,
  duration: number,
  mode: StressTestMode = "audio-vst"
): Promise<StressTestResult> {
  return invokeCommand("run_automated_stress_test", { rate, duration, mode });
}
