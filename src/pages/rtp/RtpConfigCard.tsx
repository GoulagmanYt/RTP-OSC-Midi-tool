import { useState } from "react";
import { Badge } from "../../components/ui/Badge";
import { Button } from "../../components/ui/Button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "../../components/ui/Card";
import { DraftTextInput } from "../../components/ui/DraftedInput";
import { Label } from "../../components/ui/Label";
import { Switch } from "../../components/ui/Switch";
import type { AppConfig, DeepPartial, RtpRemoteEntry, RtpSessionInfo } from "../../api-types";
import type { TranslateFn } from "./shared";
import { Plus, RefreshCcw, Trash2, Wifi } from "lucide-react";
import { RtpPortInput } from "./RtpPortInput";
import { useConfirmAction } from "../../components/ui/useConfirmAction";

type Props = {
  busy: boolean;
  config: AppConfig | null;
  discovering: boolean;
  remoteEnabled: boolean;
  remotes: RtpRemoteEntry[];
  sessions: RtpSessionInfo[];
  t: TranslateFn;
  isRemoteConnected: (remote: RtpRemoteEntry) => boolean;
  isSelectedSession: (session: RtpSessionInfo) => boolean;
  onAddRemote: () => Promise<void>;
  onConnect: (session: RtpSessionInfo) => Promise<void>;
  onRefreshSessions: () => Promise<void>;
  onRemoveRemote: (id: string) => Promise<void>;
  onSave: () => Promise<void>;
  onToggleRtp: (checked: boolean) => Promise<void>;
  onUpdateConfig: (patch: DeepPartial<AppConfig>) => Promise<void>;
  onUpdateRemote: (id: string, patch: Partial<RtpRemoteEntry>) => Promise<void>;
};

export function RtpConfigCard({
  busy,
  config,
  discovering,
  remoteEnabled,
  remotes,
  sessions,
  t,
  isRemoteConnected,
  isSelectedSession,
  onAddRemote,
  onConnect,
  onRefreshSessions,
  onRemoveRemote,
  onToggleRtp,
  onUpdateConfig,
  onUpdateRemote,
}: Props) {
  const { confirmAction, confirmation } = useConfirmAction(t);
  const [portResetNonce, setPortResetNonce] = useState(0);
  return (
    <Card>
      {confirmation}
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <Wifi className="h-5 w-5 text-muted-foreground" />
          {t("rtp.title")}
        </CardTitle>
        <CardDescription>{t("rtp.description")}</CardDescription>
      </CardHeader>
      <CardContent className="space-y-6">
        <div className="flex items-center justify-between rounded-lg border border-border/60 bg-background p-4">
          <div className="flex flex-col gap-1">
            <Label htmlFor="rtp-enabled" className="font-medium">{t("rtp.enable")}</Label>
            <p className="text-xs text-muted-foreground">{t("rtp.enableHint")}</p>
          </div>
          <Switch id="rtp-enabled" checked={config?.rtp.enabled ?? false} onCheckedChange={onToggleRtp} />
        </div>

        <div className="flex items-center justify-between rounded-lg border border-border/60 bg-background p-4">
          <div className="flex flex-col gap-1">
            <Label htmlFor="rtp-thru">{t("rtp.thruEnable")}</Label>
            <p className="text-xs text-muted-foreground">{t("rtp.thruHint")}</p>
          </div>
          <Switch id="rtp-thru" checked={config?.rtp.thruEnabled ?? false}
            onCheckedChange={(thruEnabled) => onUpdateConfig({ rtp: { thruEnabled } })} />
        </div>

        <div className="space-y-4 rounded-lg border border-border/60 bg-background p-4">
          <h3 className="text-sm font-semibold">{t("rtp.sessionConfig")}</h3>
          <div className="grid gap-4 md:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="rtp-session" className="text-sm">
                {t("rtp.sessionName")}
              </Label>
              <DraftTextInput
                id="rtp-session"
                type="text"
                placeholder="OSCMidi"
                value={config?.rtp.sessionName ?? ""}
                onCommit={(sessionName) => onUpdateConfig({ rtp: { sessionName } })}
              />
              <p className="text-xs text-muted-foreground">{t("rtp.sessionNameHint")}</p>
            </div>

            <div className="space-y-2">
              <Label htmlFor="rtp-port" className="text-sm">
                {t("rtp.portLabel")}
              </Label>
              <RtpPortInput t={t}
                id="rtp-port"
                value={config?.rtp.port}
                resetNonce={portResetNonce}
                onCommit={(port) => onUpdateConfig({ rtp: { port } })}
              />
              <p className="text-xs text-muted-foreground">{t("rtp.portHint")}</p>
            </div>
          </div>
        </div>

        <div className="space-y-4 rounded-lg border border-border/60 bg-background p-4">
          <h3 className="text-sm font-semibold">{t("rtp.remoteConfig")}</h3>
          <div className="flex items-center justify-between">
            <div className="flex flex-col gap-1">
              <Label htmlFor="rtp-remote-enabled" className="font-medium">{t("rtp.remoteEnable")}</Label>
              <p className="text-xs text-muted-foreground">{t("rtp.remoteEnableHint")}</p>
            </div>
            <Switch id="rtp-remote-enabled"
              checked={remoteEnabled}
              onCheckedChange={(checked) => onUpdateConfig({ rtp: { remoteEnabled: checked } })}
            />
          </div>
          {remoteEnabled ? (
            <div className="space-y-3">
              <div className="flex items-center justify-between">
                <div>
                  <Label className="text-sm">{t("rtp.favoritesTitle")}</Label>
                  <p className="text-xs text-muted-foreground">{t("rtp.favoritesHint")}</p>
                </div>
                <Button variant="outline" size="sm" onClick={onAddRemote}>
                  <Plus className="mr-2 h-3.5 w-3.5" />
                  {t("rtp.addFavorite")}
                </Button>
              </div>
              {remotes.length === 0 ? (
                <div className="text-xs text-muted-foreground">{t("rtp.favoritesEmpty")}</div>
              ) : (
                <div className="space-y-3">
                  {remotes.map((remote) => (
                    <div
                      key={remote.id}
                      className="space-y-3 rounded-md border border-border/60 bg-card p-3"
                    >
                      <div className="grid gap-3 md:grid-cols-3">
                        <div className="space-y-1">
                          <Label htmlFor={`rtp-name-${remote.id}`} className="text-xs">{t("rtp.favoriteName")}</Label>
                          <DraftTextInput id={`rtp-name-${remote.id}`}
                            type="text"
                            placeholder="pianoledvisualizer"
                            value={remote.name}
                            onCommit={(name) => onUpdateRemote(remote.id, { name })}
                          />
                        </div>
                        <div className="space-y-1">
                          <Label htmlFor={`rtp-host-${remote.id}`} className="text-xs">{t("rtp.favoriteHost")}</Label>
                          <DraftTextInput id={`rtp-host-${remote.id}`}
                            type="text"
                            placeholder="192.168.0.50"
                            value={remote.host}
                            onCommit={(host) => onUpdateRemote(remote.id, { host })}
                          />
                        </div>
                        <div className="space-y-1">
                          <Label htmlFor={`rtp-port-${remote.id}`} className="text-xs">{t("rtp.favoritePort")}</Label>
                          <RtpPortInput t={t}
                            id={`rtp-port-${remote.id}`}
                            value={remote.port}
                            onCommit={(port) => onUpdateRemote(remote.id, { port })}
                          />
                        </div>
                      </div>
                      <div className="flex items-center justify-between">
                        <div className="flex items-center gap-3">
                          <Switch id={`rtp-auto-${remote.id}`}
                            checked={remote.autoConnect}
                            onCheckedChange={(checked) =>
                              onUpdateRemote(remote.id, { autoConnect: checked })
                            }
                          />
                          <Label htmlFor={`rtp-auto-${remote.id}`} className="text-xs text-muted-foreground">{t("rtp.autoConnect")}</Label>
                          <Badge variant={isRemoteConnected(remote) ? "success" : "secondary"}>
                            {isRemoteConnected(remote) ? t("rtp.connected") : t("rtp.disconnected")}
                          </Badge>
                        </div>
                        <Button
                          variant="ghost"
                          size="sm"
                          onMouseDown={(e) => e.preventDefault()}
                          aria-label={t("ui.deleteFavorite", { name: remote.name })}
                          onClick={() => confirmAction(t("ui.deleteFavorite", { name: remote.name }), () => onRemoveRemote(remote.id))}
                        >
                          <Trash2 className="h-4 w-4" />
                        </Button>
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          ) : null}
        </div>

        {remoteEnabled ? (
          <div className="space-y-4 rounded-lg border border-border/60 bg-background p-4">
            <div className="flex items-center justify-between">
              <div>
                <h3 className="text-sm font-semibold">{t("rtp.discoveredTitle")}</h3>
                <p className="text-xs text-muted-foreground">{t("rtp.discoveredHint")}</p>
              </div>
              <Button variant="outline" size="sm" onClick={onRefreshSessions} disabled={discovering}>
                <RefreshCcw className="mr-2 h-3.5 w-3.5" />
                {t("common.refresh")}
              </Button>
            </div>
            <div className="space-y-2">
              {sessions.length === 0 ? (
                <div className="text-xs text-muted-foreground">{t("rtp.discoveredEmpty")}</div>
              ) : (
                sessions.map((session) => (
                  <div
                    key={`${session.name}-${session.host}-${session.port}`}
                    className="flex items-center justify-between rounded-md border border-border/60 bg-card px-3 py-2"
                  >
                    <div className="space-y-0.5">
                      <div className="text-sm font-medium">{session.name}</div>
                      <div className="text-xs text-muted-foreground">
                        {session.addresses[0] ?? session.host}:{session.port}
                      </div>
                    </div>
                    <Button
                      variant={isSelectedSession(session) ? "secondary" : "default"}
                      size="sm"
                      onClick={() => onConnect(session)}
                    >
                      {isSelectedSession(session) ? t("common.active") : t("rtp.connect")}
                    </Button>
                  </div>
                ))
              )}
            </div>
          </div>
        ) : null}

        <div className="flex justify-end gap-2 border-t pt-4">
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => confirmAction(t("ui.resetRtp"), () => {
              setPortResetNonce((prev) => prev + 1);
              onUpdateConfig({ rtp: { sessionName: "OSCMidi", port: 5004 } });
            })}
          >
            <RefreshCcw className="mr-2 h-4 w-4" />
            {t("ui.resetRtp")}
          </Button>
        </div>
      </CardContent>
    </Card>
  );
}
