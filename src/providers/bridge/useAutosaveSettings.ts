import { useEffect, useRef, useState } from "react";
import type { Dispatch, SetStateAction } from "react";
import type { AppConfig } from "../../api";
import {
  getConfigSaveGeneration,
  isAcceptedConfigReplacement,
  isConfigTransactionActive,
  isSettledConfig,
  subscribeConfigTransactions,
} from "../../config-persistence";

type AutosaveOptions = {
  config: AppConfig | null;
  save: (config: AppConfig, shouldSave?: () => boolean) => Promise<boolean | void>;
  setConfig: Dispatch<SetStateAction<AppConfig | null>>;
  onError: (error: unknown) => void;
  loadAccepted?: () => Promise<AppConfig>;
  onStateChange?: (state: "saving" | "saved" | "error") => void;
};

export function useAutosaveSettings({ config, save, setConfig, onError, loadAccepted, onStateChange }: AutosaveOptions) {
  const accepted = useRef<AppConfig | null>(null);
  const latest = useRef(config);
  const pendingSave = useRef<Promise<void>>(Promise.resolve());
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;
  const onStateChangeRef = useRef(onStateChange);
  onStateChangeRef.current = onStateChange;
  const pendingFlushRef = useRef<{ timer: number; flush: () => void } | null>(null);
  const [transactionVersion, setTransactionVersion] = useState(0);

  useEffect(
    () => subscribeConfigTransactions(() => setTransactionVersion((version) => version + 1)),
    []
  );

  useEffect(() => {
    const flushOnUnload = () => {
      const pending = pendingFlushRef.current;
      if (pending) {
        window.clearTimeout(pending.timer);
        pendingFlushRef.current = null;
        pending.flush();
      }
    };
    window.addEventListener("beforeunload", flushOnUnload);
    window.addEventListener("pagehide", flushOnUnload);
    return () => {
      window.removeEventListener("beforeunload", flushOnUnload);
      window.removeEventListener("pagehide", flushOnUnload);
    };
  }, []);

  useEffect(() => {
    latest.current = config;
    if (!config) {
      return;
    }
    if (!accepted.current || isAcceptedConfigReplacement(config)) {
      accepted.current = config;
      onStateChangeRef.current?.("saved");
      return;
    }
    if (config === accepted.current) {
      return;
    }
    if (isConfigTransactionActive()) {
      onStateChangeRef.current?.("saving");
      return;
    }
    if (isSettledConfig(config) || JSON.stringify(config) === JSON.stringify(accepted.current)) {
      accepted.current = config;
      onStateChangeRef.current?.("saved");
      return;
    }

    onStateChangeRef.current?.("saving");
    const generation = getConfigSaveGeneration();
    const shouldSave = () =>
      latest.current === config &&
      !isConfigTransactionActive() &&
      getConfigSaveGeneration() === generation;
    const executeFlush = () => {
      pendingSave.current = pendingSave.current.then(async () => {
        // A delayed save must never overwrite a newer edit or a rollback.
        if (!shouldSave()) return;
        try {
          const saved = await save(config, shouldSave);
          if (saved !== false) {
            accepted.current = config;
            if (latest.current === config) onStateChangeRef.current?.("saved");
          }
        } catch (error) {
          console.error("Auto-save failed", error);
          onErrorRef.current(error);
          if (latest.current === config) onStateChangeRef.current?.("error");
          let restored = accepted.current;
          if (loadAccepted) {
            try {
              restored = await loadAccepted();
            } catch (loadError) {
              console.error("Failed to reload accepted configuration", loadError);
            }
          }
          if (getConfigSaveGeneration() !== generation) return;
          accepted.current = restored;
          setConfig((current) => current === config ? restored : current);
        }
      });
    };
    const timer = window.setTimeout(() => {
      pendingFlushRef.current = null;
      executeFlush();
    }, 350);
    pendingFlushRef.current = { timer, flush: executeFlush };

    return () => {
      window.clearTimeout(timer);
      if (pendingFlushRef.current?.timer === timer) {
        pendingFlushRef.current = null;
      }
    };
  }, [config, save, setConfig, loadAccepted, transactionVersion]);
}
