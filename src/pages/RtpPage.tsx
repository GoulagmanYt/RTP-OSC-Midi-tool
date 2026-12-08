import { useEffect, useState, useCallback, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import { getRtpParticipants, refreshRtpSessions } from "../api";
import type { RtpParticipantInfo, RtpSessionInfo } from "../api";
import { RTP_VIRTUAL_INPUT } from "../constants";
import { useBridgeCore } from "../providers/BridgeProvider";
import { useI18n } from "../providers/LanguageProvider";
import { RtpAboutCard } from "./rtp/RtpAboutCard";
import { RtpConfigCard } from "./rtp/RtpConfigCard";
import { RtpParticipantsCard } from "./rtp/RtpParticipantsCard";
import { RtpStatusCard } from "./rtp/RtpStatusCard";
import {
  buildRemoteConnectionChecker,
  isSelectedSession,
  mergeSessionIntoRemotes,
  syncAutoConnectRemotes,
} from "./rtp/utils";
import { toast } from "sonner";
import { getErrorMessage } from "../api-errors";

export default function RtpPage() {
  const { config, updateConfig, saveConfig, status } = useBridgeCore();
  const [busy, setBusy] = useState(false);
  const [discovering, setDiscovering] = useState(false);
  const [sessions, setSessions] = useState<RtpSessionInfo[]>([]);
  const [participants, setParticipants] = useState<RtpParticipantInfo[]>([]);
  const { t } = useI18n();
  const tRef = useRef(t);
  tRef.current = t;
  const remoteEnabled = config?.rtp.remoteEnabled ?? false;
  const remotes = config?.rtp.remotes ?? [];
  const remotesRef = useRef(remotes);
  remotesRef.current = remotes;
  const mountedRef = useRef(true);
  const sessionRevisionRef = useRef(0);

  const refreshSessions = useCallback(async () => {
    if (!mountedRef.current) return;
    const revision = ++sessionRevisionRef.current;
    setDiscovering(true);
    try {
      const listed = await refreshRtpSessions();
      if (mountedRef.current && sessionRevisionRef.current === revision) {
        setSessions(listed);
      }
    } catch (e) {
      if (mountedRef.current && sessionRevisionRef.current === revision) {
        console.error("Failed to list RTP sessions", e);
        toast.error(getErrorMessage(e) || tRef.current("toasts.rtp.discoveryFailed"));
      }
    } finally {
      if (mountedRef.current && sessionRevisionRef.current === revision) {
        setDiscovering(false);
      }
    }
  }, []);
  
  useEffect(() => {
    mountedRef.current = true;
    let disposed = false;
    let participantRevision = 0;
    const subscriptions = new Set<() => void>();
    const register = (unlisten: () => void) => {
      if (disposed) unlisten();
      else subscriptions.add(unlisten);
    };
    const unlistenSessions = listen<RtpSessionInfo[]>("rtp:sessions", (event) => {
      if (disposed) return;
      sessionRevisionRef.current += 1;
      setSessions(event.payload);
      setDiscovering(false);
    });
    const unlistenParticipants = listen<RtpParticipantInfo[]>("rtp:participants", (event) => {
      if (disposed) return;
      participantRevision += 1;
      setParticipants(event.payload);
    });
    void unlistenSessions.then(register).catch((error) => {
      console.error("Failed to subscribe to RTP sessions", error);
    });
    void unlistenParticipants.then(async (unlisten) => {
      register(unlisten);
      if (disposed) return;
      const revision = participantRevision;
      const snapshot = await getRtpParticipants();
      // An event received while the snapshot was in flight is more recent.
      if (!disposed && participantRevision === revision) setParticipants(snapshot);
    }).catch((error) => {
      console.error("Failed to load RTP participants", error);
    });
    return () => {
      mountedRef.current = false;
      disposed = true;
      sessionRevisionRef.current += 1;
      subscriptions.forEach((unlisten) => unlisten());
    };
  }, []);

  useEffect(() => {
    if (remoteEnabled) {
      refreshSessions();
    } else {
      sessionRevisionRef.current += 1;
      setSessions([]);
      setDiscovering(false);
    }
  }, [remoteEnabled, refreshSessions]);

  useEffect(() => {
    if (!status?.rtpActive && !remoteEnabled && config?.midi.inputDevice !== RTP_VIRTUAL_INPUT) {
      setParticipants([]);
    }
  }, [status?.rtpActive, remoteEnabled, config?.midi.inputDevice]);

  useEffect(() => {
    if (!remoteEnabled || sessions.length === 0) return;
    const currentRemotes = remotesRef.current;
    if (currentRemotes.length === 0) return;
    const result = syncAutoConnectRemotes(currentRemotes, sessions);
    if (result.changed) {
      updateConfig({ rtp: { remotes: result.remotes } });
    }
  }, [remoteEnabled, sessions, updateConfig]);

  const handleSave = async () => {
    setBusy(true);
    try {
      await saveConfig();
      toast.success(t("toasts.settings.configSaved"));
    } catch (error) {
      toast.error(getErrorMessage(error) || t("toasts.settings.configSaveFailed"));
    } finally {
      setBusy(false);
    }
  };

  const handleToggleRtp = async (checked: boolean) => {
    await updateConfig({ rtp: { enabled: checked } });
  };

  const makeRemoteId = () =>
    typeof crypto !== "undefined" && "randomUUID" in crypto
      ? crypto.randomUUID()
      : `rtp-${Date.now()}-${Math.random().toString(16).slice(2)}`;

  const updateRemote = async (id: string, patch: Partial<(typeof remotes)[number]>) => {
    const next = remotesRef.current.map((remote) => (remote.id === id ? { ...remote, ...patch } : remote));
    await updateConfig({ rtp: { remotes: next } });
  };

  const addRemote = async () => {
    const next = [
      ...remotesRef.current,
      {
        id: makeRemoteId(),
        name: "",
        host: "",
        port: 5004,
        autoConnect: true,
      },
    ];
    await updateConfig({ rtp: { remotes: next } });
  };

  const removeRemote = async (id: string) => {
    await updateConfig({ rtp: { remotes: remotesRef.current.filter((remote) => remote.id !== id) } });
  };

  const handleConnect = async (session: RtpSessionInfo) => {
    const next = mergeSessionIntoRemotes(remotesRef.current, session, makeRemoteId);
    await updateConfig({ rtp: { remoteEnabled: true, remotes: next } });
  };

  const isRemoteConnected = buildRemoteConnectionChecker(participants);

  return (
    <div className="space-y-6">
      <RtpConfigCard
        busy={busy}
        config={config}
        discovering={discovering}
        remoteEnabled={remoteEnabled}
        remotes={remotes}
        sessions={sessions}
        t={t}
        isRemoteConnected={isRemoteConnected}
        isSelectedSession={(session) => isSelectedSession(remotes, session)}
        onAddRemote={addRemote}
        onConnect={handleConnect}
        onRefreshSessions={refreshSessions}
        onRemoveRemote={removeRemote}
        onSave={handleSave}
        onToggleRtp={handleToggleRtp}
        onUpdateConfig={updateConfig}
        onUpdateRemote={updateRemote}
      />
      <RtpParticipantsCard participants={participants} t={t} />
      <RtpStatusCard config={config} status={status} t={t} />
      <RtpAboutCard t={t} />
    </div>
  );
}
