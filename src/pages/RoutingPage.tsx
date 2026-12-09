import { useMemo, useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useBridgeCore } from "../providers/BridgeProvider";
import { panicMidi, sendTestMidi, setMasterGain } from "../api";
import type { MidiActivityInfo } from "../api";
import { useI18n } from "../providers/LanguageProvider";
import { AdvancedRoutingCard } from "./routing/AdvancedRoutingCard";
import { BasicRoutingCard } from "./routing/BasicRoutingCard";
import { RoutingStatusCard } from "./routing/RoutingStatusCard";
import { TestMidiCard } from "./routing/TestMidiCard";
import { buildMidiInputPatch, clampNullableMidiNumber, displayPortName as displayPortNameLabel, formatNote } from "./routing/shared";
import { toast } from "sonner";
import { getErrorMessage } from "../api-errors";
import { isDeveloperMode } from "../developer-mode";
import { useConfirmAction } from "../components/ui/useConfirmAction";

export default function RoutingPage() {
  const { config, status, updateConfig, midiInputs, midiOutputs, refreshLists } = useBridgeCore();
  const { t } = useI18n();
  const { confirmAction, confirmation } = useConfirmAction(t);
  const [activity, setActivity] = useState<MidiActivityInfo[]>([]);
  const [testChannel, setTestChannel] = useState(1);
  const [testNote, setTestNote] = useState(60);
  const [testVelocity, setTestVelocity] = useState(100);
  const [testCc, setTestCc] = useState(1);
  const [testCcValue, setTestCcValue] = useState(64);

  const inputsList = useMemo(() => (Array.isArray(midiInputs) ? midiInputs : []), [midiInputs]);
  const outputsList = useMemo(() => (Array.isArray(midiOutputs) ? midiOutputs : []), [midiOutputs]);
  const profiles = config?.midi.routingProfiles ?? [];
  const assignments = config?.midi.routingAssignments ?? [];
  const profilesRef = useRef(profiles);
  profilesRef.current = profiles;
  const assignmentsRef = useRef(assignments);
  assignmentsRef.current = assignments;
  const sourceOptions = useMemo(() => {
    const rtpSource = config?.rtp.sessionName ? `RTP:${config.rtp.sessionName}` : "RTP:OSCMidi";
    const merged = [rtpSource, ...inputsList];
    return Array.from(new Set(merged)).filter(Boolean);
  }, [config?.rtp.sessionName, inputsList]);

  useEffect(() => {
    let disposed = false;
    const subscription = listen<MidiActivityInfo[]>("midi:activity", (event) => {
      if (!disposed) {
        setActivity(event.payload);
      }
    }).catch((error) => {
      console.error("Failed to subscribe to MIDI activity", error);
      return null;
    });
    return () => {
      disposed = true;
      void subscription.then((fn) => fn?.()).catch(() => undefined);
    };
  }, []);

  const handleGainChange = useCallback(
    async (gain: number) => {
      try {
        if (status?.audioRunning) {
          await setMasterGain(gain);
        }
        await updateConfig({ audio: { gainDb: gain } });
      } catch (e) {
        console.error("Failed to set master gain", e);
        toast.error(getErrorMessage(e) || t("toasts.settings.configSaveFailed"));
      }
    },
    [status, t, updateConfig]
  );

  const rtpConfig = config?.rtp;
  const currentMidiInput = config?.midi.inputDevice ?? null;
  const handleMidiInChange = useCallback(
    (value: string) => {
      const { patch, rtpStaysActive } = buildMidiInputPatch(value, rtpConfig);
      updateConfig(patch);
      if (currentMidiInput !== patch.midi.inputDevice && rtpStaysActive) {
        toast.warning(t("routing.rtpStaysActive"));
      }
    },
    [rtpConfig, currentMidiInput, t, updateConfig]
  );

  const handleMidiOutChange = useCallback(
    (value: string) => {
      updateConfig({ midi: { outputDevice: value || null } });
    },
    [updateConfig]
  );

  const handleChannelFilterChange = useCallback(
    (e: React.ChangeEvent<HTMLInputElement>) => {
      updateConfig({
        midi: {
          channelFilter: clampNullableMidiNumber(e.target.value, 1, 16),
        },
      });
    },
    [updateConfig]
  );

  const makeId = () =>
    typeof crypto !== "undefined" && "randomUUID" in crypto
      ? crypto.randomUUID()
      : `profile-${Date.now()}-${Math.random().toString(16).slice(2)}`;

  const updateProfile = (id: string, patch: Partial<(typeof profiles)[number]>) => {
    const next = profilesRef.current.map((profile) => (profile.id === id ? { ...profile, ...patch } : profile));
    profilesRef.current = next;
    updateConfig({ midi: { routingProfiles: next } });
  };

  const addProfile = () => {
    const next = [
      ...profilesRef.current,
      {
        id: makeId(),
        name: t("ui.newProfile", { number: profilesRef.current.length + 1 }),
        enabled: true,
        channelFilter: null,
        noteMin: null,
        noteMax: null,
        ccMap: [],
        programMap: [],
      },
    ];
    profilesRef.current = next;
    updateConfig({ midi: { routingProfiles: next } });
  };

  const removeProfile = (id: string) => {
    const nextProfiles = profilesRef.current.filter((profile) => profile.id !== id);
    const nextAssignments = assignmentsRef.current.filter((assignment) => assignment.profileId !== id);
    profilesRef.current = nextProfiles;
    assignmentsRef.current = nextAssignments;
    updateConfig({ midi: { routingProfiles: nextProfiles, routingAssignments: nextAssignments } });
  };

  const updateProfileMap = (
    id: string,
    mapKey: "ccMap" | "programMap",
    index: number,
    patch: Partial<(typeof profiles)[number]["ccMap"][number]>
  ) => {
    const next = profilesRef.current.map((profile) => {
      if (profile.id !== id) return profile;
      const map = profile[mapKey].map((entry, idx) => (idx === index ? { ...entry, ...patch } : entry));
      return { ...profile, [mapKey]: map };
    });
    profilesRef.current = next;
    updateConfig({ midi: { routingProfiles: next } });
  };

  const addProfileMap = (id: string, mapKey: "ccMap" | "programMap") => {
    const next = profilesRef.current.map((profile) => {
      if (profile.id !== id) return profile;
      return { ...profile, [mapKey]: [...profile[mapKey], { from: 0, to: 0 }] };
    });
    profilesRef.current = next;
    updateConfig({ midi: { routingProfiles: next } });
  };

  const removeProfileMap = (id: string, mapKey: "ccMap" | "programMap", index: number) => {
    const next = profilesRef.current.map((profile) => {
      if (profile.id !== id) return profile;
      return { ...profile, [mapKey]: profile[mapKey].filter((_, idx) => idx !== index) };
    });
    profilesRef.current = next;
    updateConfig({ midi: { routingProfiles: next } });
  };

  const addAssignment = () => {
    if (profilesRef.current.length === 0) return;
    const source = sourceOptions[0] ?? "";
    const next = [...assignmentsRef.current, { source, profileId: profilesRef.current[0].id }];
    assignmentsRef.current = next;
    updateConfig({ midi: { routingAssignments: next } });
  };

  const updateAssignment = (index: number, patch: Partial<(typeof assignments)[number]>) => {
    const next = assignmentsRef.current.map((assignment, idx) => (idx === index ? { ...assignment, ...patch } : assignment));
    assignmentsRef.current = next;
    updateConfig({ midi: { routingAssignments: next } });
  };

  const removeAssignment = (index: number) => {
    const next = assignmentsRef.current.filter((_, idx) => idx !== index);
    assignmentsRef.current = next;
    updateConfig({ midi: { routingAssignments: next } });
  };

  const handleTestNote = async () => {
    try {
      await sendTestMidi({
        kind: "note",
        channel: testChannel,
        note: testNote,
        velocity: testVelocity,
        cc: 0,
        value: 0,
      });
    } catch (e) {
      console.error("Failed to send test note", e);
      toast.error(getErrorMessage(e) || t("toasts.routing.testMidiFailed"));
    }
  };

  const handleTestCc = async () => {
    try {
      await sendTestMidi({
        kind: "cc",
        channel: testChannel,
        note: 0,
        velocity: 0,
        cc: testCc,
        value: testCcValue,
      });
    } catch (e) {
      console.error("Failed to send test CC", e);
      toast.error(getErrorMessage(e) || t("toasts.routing.testMidiFailed"));
    }
  };

  const handleReset = () => {
    const { patch } = buildMidiInputPatch(null, rtpConfig);
    if (status?.audioRunning) {
      void setMasterGain(0).catch((e) => {
        console.error("Failed to set master gain", e);
        toast.error(getErrorMessage(e) || t("toasts.settings.configSaveFailed"));
      });
    }
    updateConfig({
      ...patch,
      midi: {
        ...patch.midi,
        outputDevice: null,
        channelFilter: null,
        thruEnabled: true,
      },
      audio: {
        gainDb: 0,
      },
    });
  };

  const handlePanic = async () => {
    try {
      await panicMidi();
      toast.success(t("toasts.routing.panicSent"));
    } catch (e) {
      console.error("Failed to send MIDI panic", e);
      toast.error(getErrorMessage(e) || t("toasts.routing.panicFailed"));
    }
  };

  const displayPortName = (name: string) => displayPortNameLabel(name, t);

  return (
    <div className="space-y-6">
      {confirmation}
      <BasicRoutingCard
        config={config}
        inputsList={inputsList}
        outputsList={outputsList}
        t={t}
        onMidiInChange={handleMidiInChange}
        onMidiOutChange={handleMidiOutChange}
        onChannelFilterChange={handleChannelFilterChange}
        onRefreshLists={refreshLists}
        onReset={() => confirmAction(t("ui.resetRouting"), handleReset)}
        onPanic={handlePanic}
        onUpdateConfig={updateConfig}
        onGainChange={handleGainChange}
        displayPortName={displayPortName}
      />
      <AdvancedRoutingCard
        t={t}
        profiles={profiles}
        assignments={assignments}
        sourceOptions={sourceOptions}
        addProfile={addProfile}
        removeProfile={removeProfile}
        updateProfile={updateProfile}
        updateProfileMap={updateProfileMap}
        addProfileMap={addProfileMap}
        removeProfileMap={removeProfileMap}
        addAssignment={addAssignment}
        updateAssignment={updateAssignment}
        removeAssignment={removeAssignment}
      />
      {isDeveloperMode(config) && (
        <TestMidiCard
          t={t}
          testChannel={testChannel}
          testNote={testNote}
          testVelocity={testVelocity}
          testCc={testCc}
          testCcValue={testCcValue}
          setTestChannel={setTestChannel}
          setTestNote={setTestNote}
          setTestVelocity={setTestVelocity}
          setTestCc={setTestCc}
          setTestCcValue={setTestCcValue}
          onTestNote={handleTestNote}
          onTestCc={handleTestCc}
        />
      )}
      <RoutingStatusCard
        t={t}
        config={config}
        status={status}
        activity={activity}
        displayPortName={displayPortName}
        formatNote={formatNote}
      />
    </div>
  );
}
