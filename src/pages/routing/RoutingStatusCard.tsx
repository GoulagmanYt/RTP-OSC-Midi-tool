import { useEffect, useState } from "react";
import type { AppConfig, MidiActivityInfo, RuntimeStatus } from "../../api";
import { Activity } from "lucide-react";

import { Badge } from "../../components/ui/Badge";
import { Card, CardContent, CardHeader, CardTitle } from "../../components/ui/Card";

import type { Translate } from "./shared";

type Props = {
  t: Translate;
  config: AppConfig | null;
  status: RuntimeStatus | null;
  activity: MidiActivityInfo[];
  displayPortName: (name: string) => string;
  formatNote: (note?: number | null) => string;
};

const ACTIVITY_ACTIVE_MS = 1200;

export function RoutingStatusCard({ t, config, status, activity, displayPortName, formatNote }: Props) {
  const [, setActivityTick] = useState(0);
  const now = Date.now();
  const running = Boolean(status?.running);
  const nextExpirationMs = running
    ? activity.reduce<number | null>((soonest, item) => {
        if (typeof item.lastSeenMs !== "number") return soonest;
        const remaining = ACTIVITY_ACTIVE_MS - (now - item.lastSeenMs);
        if (remaining <= 0) return soonest;
        return soonest === null ? remaining : Math.min(soonest, remaining);
      }, null)
    : null;

  useEffect(() => {
    if (nextExpirationMs === null) return;
    const timer = window.setTimeout(() => {
      setActivityTick((tick) => tick + 1);
    }, nextExpirationMs);
    return () => window.clearTimeout(timer);
  }, [nextExpirationMs, activity, running]);

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2 text-sm">
          <Activity className="h-4 w-4" />
          {t("routing.statusTitle")}
        </CardTitle>
      </CardHeader>
      <CardContent className="space-y-3">
        <div className="grid gap-3 md:grid-cols-3">
          <div className="flex items-center justify-between rounded-lg border border-border/60 bg-background p-3">
            <span className="text-sm text-muted-foreground">{t("routing.input")}</span>
            <Badge variant={config?.midi.inputDevice ? "success" : "secondary"}>
              {config?.midi.inputDevice ? displayPortName(config.midi.inputDevice) : t("routing.notConfigured")}
            </Badge>
          </div>
          <div className="flex items-center justify-between rounded-lg border border-border/60 bg-background p-3">
            <span className="text-sm text-muted-foreground">{t("routing.output")}</span>
            <Badge variant={config?.midi.outputDevice ? "success" : "secondary"}>
              {config?.midi.outputDevice ? displayPortName(config.midi.outputDevice) : t("routing.notConfigured")}
            </Badge>
          </div>
          <div className="flex items-center justify-between rounded-lg border border-border/60 bg-background p-3">
            <span className="text-sm text-muted-foreground">{t("routing.bridge")}</span>
            <Badge variant={status?.running ? "success" : "secondary"}>
              {status?.running ? t("common.active") : t("common.stopped")}
            </Badge>
          </div>
        </div>
        <p className="text-xs text-muted-foreground">{t("routing.tip")}</p>
        <div className="space-y-3 border-t pt-4">
          <h4 className="text-sm font-semibold">{t("routing.activityTitle")}</h4>
          {activity.length === 0 ? (
            <div className="text-xs text-muted-foreground">{t("routing.activityEmpty")}</div>
          ) : (
            <div className="space-y-2">
              {activity.map((item) => {
                const isActive = running && typeof item.lastSeenMs === "number" && now - item.lastSeenMs < ACTIVITY_ACTIVE_MS;
                const level = Math.min(item.messagesPerSec ?? 0, 60);
                return (
                  <div
                    key={item.source}
                    className="flex items-center justify-between rounded-md border border-border/60 bg-card px-3 py-2"
                  >
                    <div className="flex items-center gap-3">
                      <span className={`h-2.5 w-2.5 shrink-0 rounded-full ${isActive ? "bg-success" : "bg-muted-foreground"}`} aria-hidden="true" />
                      <span className="text-xs text-muted-foreground">{t(isActive ? "ui.activityActive" : "ui.activityInactive")}</span>
                      <div>
                        <div className="text-sm font-medium">{item.source}</div>
                        <div className="text-xs text-muted-foreground">
                          {t("routing.activityNote")} {formatNote(item.lastNote)} - {t("routing.activityChannel")} {item.lastChannel ?? "--"}
                        </div>
                      </div>
                    </div>
                    <div className="space-y-1 text-right">
                      <div className="text-sm font-semibold">{item.messagesPerSec ?? 0}/s</div>
                      <div className="h-1.5 w-20 overflow-hidden rounded-full bg-secondary">
                        <div className="h-full bg-primary" style={{ width: `${(level / 60) * 100}%` }} />
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </CardContent>
    </Card>
  );
}
