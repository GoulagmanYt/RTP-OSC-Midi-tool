import { act, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { RuntimeStatus } from "../../api-types";
import { RoutingStatusCard } from "./RoutingStatusCard";

afterEach(() => {
  vi.useRealTimers();
});

describe("routing activity", () => {
  it.each([
    { running: true, age: 0, active: true },
    { running: false, age: 0, active: false },
    { running: undefined, age: 0, active: false },
    { running: true, age: 2000, active: false },
  ])("shows active=$active for running=$running and age=$age", ({ running, age, active }) => {
    render(<RoutingStatusCard
      config={null}
      status={running === undefined ? null : { running } as RuntimeStatus}
      activity={[{ source: "Keyboard", messagesPerSec: 10, lastSeenMs: Date.now() - age }]}
      t={(key) => key}
      displayPortName={(name) => name}
      formatNote={() => "--"}
    />);

    expect(screen.getByText(active ? "ui.activityActive" : "ui.activityInactive")).toBeTruthy();
    expect(screen.queryByText(active ? "ui.activityInactive" : "ui.activityActive")).toBeNull();
  });

  it("transitions an active source back to inactive after 1.2s without external re-renders", () => {
    vi.useFakeTimers();
    const startMs = 100_000;
    vi.setSystemTime(startMs);

    render(<RoutingStatusCard
      config={null}
      status={{ running: true } as RuntimeStatus}
      activity={[{ source: "Keyboard", messagesPerSec: 10, lastSeenMs: startMs }]}
      t={(key) => key}
      displayPortName={(name) => name}
      formatNote={() => "--"}
    />);

    expect(screen.getByText("ui.activityActive")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(1199);
    });
    expect(screen.getByText("ui.activityActive")).toBeTruthy();

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(screen.getByText("ui.activityInactive")).toBeTruthy();
    expect(vi.getTimerCount()).toBe(0);
  });
});
