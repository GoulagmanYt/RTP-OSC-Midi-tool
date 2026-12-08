import { useEffect } from "react";
import * as api from "../../api";
import { getErrorMessage } from "../../api-errors";
import { markAcceptedConfig } from "../../config-persistence";

type BootstrapOptions = {
  setConfig: (config: api.AppConfig) => void;
  beginStatusUpdate: () => (status: api.RuntimeStatus) => void;
  setPreflight: (report: api.PreflightReport | null) => void;
  setIsLoading: (loading: boolean) => void;
  setInitializationError: (message: string | null) => void;
  refreshStatus: () => Promise<void>;
  refreshLists: () => Promise<void>;
  refreshAudioDevices: (backend?: string | null) => Promise<void>;
};

export function useAppBootstrap({
  setConfig,
  beginStatusUpdate,
  setPreflight,
  setIsLoading,
  setInitializationError,
  refreshStatus,
  refreshLists,
  refreshAudioDevices,
}: BootstrapOptions) {
  useEffect(() => {
    let cancelled = false;

    const bootstrap = async () => {
      setInitializationError(null);
      try {
        const config = await api.getConfig();
        if (cancelled) {
          return;
        }

        setConfig(markAcceptedConfig(config));
        await Promise.all([
          refreshStatus(),
          refreshLists(),
          config.audio.backend ? refreshAudioDevices(config.audio.backend) : Promise.resolve(),
        ]);
        if (cancelled) return;

        try {
          const report = await api.preflightCheck();
          if (!cancelled) {
            setPreflight(report);
          }
        } catch (error) {
          console.warn("Preflight check failed at init", error);
        }

        if (cancelled) return;
        if (config.ui.autoStart) {
          try {
            const acceptStatus = beginStatusUpdate();
            const status = await api.startBridge(config);
            if (!cancelled) {
              acceptStatus(status);
              await refreshStatus();
            }
          } catch (error) {
            console.error("Auto-start bridge failed", error);
            if (!cancelled) {
              await refreshStatus();
            }
          }
        }
      } catch (error) {
        console.error("Initialization failed", error);
        if (!cancelled) {
          setInitializationError(getErrorMessage(error) || "Native initialization failed");
        }
      } finally {
        if (!cancelled) {
          setIsLoading(false);
        }
      }
    };

    bootstrap();

    return () => {
      cancelled = true;
    };
  }, [
    beginStatusUpdate,
    refreshAudioDevices,
    refreshLists,
    refreshStatus,
    setConfig,
    setInitializationError,
    setIsLoading,
    setPreflight,
  ]);
}
