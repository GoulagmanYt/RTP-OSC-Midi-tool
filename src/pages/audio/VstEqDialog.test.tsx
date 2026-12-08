import { fireEvent, render, screen, within, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { createDefaultVstEqSettings } from "./eq";
import { VstEqDialog } from "./VstEqDialog";

vi.mock("../../providers/LanguageProvider", () => ({
  useI18n: () => ({ t: (key: string) => key }),
}));

describe("VstEqDialog", () => {
  it("names bypass and announces frequencies in Hz rather than slider coordinates", () => {
    render(<VstEqDialog open pluginName="Piano" settings={createDefaultVstEqSettings()}
      sampleRate={48000} t={(key) => key} onOpenChange={vi.fn()} onChange={vi.fn()} onReset={vi.fn()} />);
    expect(screen.getByRole("switch", { name: /audio.eq.enabled/ })).toBeTruthy();
    expect(screen.getAllByRole("slider", { name: /audio\.eq\.frequency/ })[0].getAttribute("aria-valuetext")).toBe("120 units.hz");
    expect(screen.getByRole("img").querySelectorAll("text")).toHaveLength(0);
  });
  it("ends the graph at Nyquist when the active sample rate is low", () => {
    render(<VstEqDialog open pluginName="Piano" settings={createDefaultVstEqSettings()}
      sampleRate={8_000} t={(key) => key} onOpenChange={vi.fn()}
      onChange={vi.fn()} onReset={vi.fn()} />);
    const graph = screen.getByRole("img");
    expect(graph.textContent).not.toContain("20k");
    expect(graph.textContent).toContain("4k");
  });
  it("shows the selected plugin and requires confirmation before resetting EQ", async () => {
    const onChange = vi.fn();
    const onReset = vi.fn();
    const settings = createDefaultVstEqSettings();
    const t = (key: string, values?: Record<string, string | number>) =>
      values?.plugin ? `${key}:${values.plugin}` : key;

    render(
      <VstEqDialog
        open
        pluginName="Concert Piano"
        settings={settings}
        sampleRate={48_000}
        t={t}
        onOpenChange={vi.fn()}
        onChange={onChange}
        onReset={onReset}
      />
    );

    expect(screen.getByText("audio.eq.description:Concert Piano")).toBeTruthy();
    expect(screen.getByRole("img", { name: "audio.eq.responseGraph" })).toBeTruthy();
    fireEvent.click(screen.getByRole("switch"));
    expect(onChange).toHaveBeenCalledWith({ ...settings, enabled: true });
    const lowGain = screen.getByLabelText("audio.eq.lowBand · audio.eq.gain (units.db)");
    fireEvent.change(lowGain, { target: { value: "-99" } });
    fireEvent.blur(lowGain);
    expect(onChange).toHaveBeenCalledWith({
      ...settings,
      lowShelf: { ...settings.lowShelf, gainDb: -18 },
    });
    fireEvent.click(screen.getByRole("button", { name: /audio.eq.reset/ }));
    expect(onReset).not.toHaveBeenCalled();
    const confirmation = screen.getByRole("dialog", { name: "audio.eq.reset" });
    fireEvent.click(within(confirmation).getByRole("button", { name: "audio.eq.reset" }));
    await waitFor(() => expect(onReset).toHaveBeenCalledOnce());
  });

  it("ignores blank numeric commits without clamping them to zero", () => {
    const onChange = vi.fn();
    const settings = createDefaultVstEqSettings();
    settings.lowShelf.gainDb = 6;
    render(
      <VstEqDialog
        open
        pluginName="Piano"
        settings={settings}
        sampleRate={48_000}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onChange={onChange}
        onReset={vi.fn()}
      />
    );

    const lowFreq = screen.getByLabelText("audio.eq.lowBand · audio.eq.frequency (units.hz)") as HTMLInputElement;
    fireEvent.change(lowFreq, { target: { value: "" } });
    fireEvent.blur(lowFreq);
    expect(onChange).not.toHaveBeenCalled();
    expect(lowFreq.value).toBe("120");

    const lowGain = screen.getByLabelText("audio.eq.lowBand · audio.eq.gain (units.db)") as HTMLInputElement;
    fireEvent.change(lowGain, { target: { value: "   " } });
    fireEvent.blur(lowGain);
    expect(onChange).not.toHaveBeenCalled();
    expect(lowGain.value).toBe("6");
  });

  it("keeps slider drags in local draft state and commits once on release", () => {
    const onChange = vi.fn();
    const onLiveChange = vi.fn();
    const settings = createDefaultVstEqSettings();
    const { rerender, unmount } = render(
      <VstEqDialog
        open
        pluginName="Piano"
        settings={settings}
        sampleRate={48_000}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onChange={onChange}
        onLiveChange={onLiveChange}
        onReset={vi.fn()}
      />
    );

    const lowGainSlider = screen.getByRole("slider", { name: "audio.eq.lowBand · audio.eq.gain" }) as HTMLInputElement;
    fireEvent.change(lowGainSlider, { target: { value: "3" } });
    fireEvent.change(lowGainSlider, { target: { value: "6" } });
    expect(lowGainSlider.value).toBe("6");
    expect(onLiveChange).toHaveBeenCalledTimes(2);
    expect(onLiveChange).toHaveBeenLastCalledWith({
      ...settings,
      lowShelf: { ...settings.lowShelf, gainDb: 6 },
    });
    expect(onChange).not.toHaveBeenCalled();

    fireEvent.pointerUp(lowGainSlider);
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith({
      ...settings,
      lowShelf: { ...settings.lowShelf, gainDb: 6 },
    });
    // Subsequent blur after pointerUp must not duplicate the commit.
    fireEvent.blur(lowGainSlider);
    expect(onChange).toHaveBeenCalledTimes(1);

    // External settings change resets local draft.
    fireEvent.change(lowGainSlider, { target: { value: "9" } });
    expect(lowGainSlider.value).toBe("9");
    const externalSettings = { ...createDefaultVstEqSettings(), lowShelf: { frequencyHz: 120, gainDb: -4 } };
    rerender(
      <VstEqDialog
        open
        pluginName="Organ"
        settings={externalSettings}
        sampleRate={48_000}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onChange={onChange}
        onLiveChange={onLiveChange}
        onReset={vi.fn()}
      />
    );
    expect(lowGainSlider.value).toBe("-4");

    // Unmounting with an uncommitted drag commits the final draft.
    fireEvent.change(lowGainSlider, { target: { value: "5" } });
    expect(onChange).toHaveBeenCalledTimes(1);
    unmount();
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith({
      ...externalSettings,
      lowShelf: { ...externalSettings.lowShelf, gainDb: 5 },
    });
  });
});
