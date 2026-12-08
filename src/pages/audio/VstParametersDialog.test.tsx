import { fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import type { VstParameter } from "../../api-types";
import { VstParametersDialog } from "./VstParametersDialog";

vi.mock("../../providers/LanguageProvider", () => ({
  useI18n: () => ({ t: (key: string) => key }),
}));

function makeParams(count: number, idOffset = 0): VstParameter[] {
  return Array.from({ length: count }, (_, index) => ({
    index,
    id: idOffset + index,
    name: `Param ${index}`,
    value: 0.25,
    min: 0,
    max: 1,
    default: 0.25,
    flags: 0,
    stepCount: 0,
    unitId: 0,
    unit: "",
  }));
}

describe("VstParametersDialog", () => {
  it("keeps parameters beyond index 100 mounted when their values change", () => {
    const onParamChange = vi.fn();
    function Harness() {
      const [params, setParams] = useState<VstParameter[]>(() => makeParams(140));
      return (
        <VstParametersDialog
          open
          params={params}
          loading={false}
          t={(key) => key}
          onOpenChange={vi.fn()}
          onParamChange={(index, value) => {
            onParamChange(index, value);
            setParams((prev) => prev.map((p) => (p.index === index ? { ...p, value } : p)));
          }}
        />
      );
    }

    render(<Harness />);
    expect(screen.queryByRole("slider", { name: "Param 105" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /common\.loading/ }));
    const slider = screen.getByRole("slider", { name: "Param 105" }) as HTMLInputElement;
    expect(slider.value).toBe("0.25");

    fireEvent.change(slider, { target: { value: "0.75" } });
    expect(onParamChange).toHaveBeenCalledWith(105, 0.75);
    const updatedSlider = screen.getByRole("slider", { name: "Param 105" }) as HTMLInputElement;
    expect(updatedSlider.value).toBe("0.75");
  });

  it("resets the visible window when closed or when the parameter catalog changes", () => {
    const firstCatalog = makeParams(140, 0);
    const secondCatalog = makeParams(140, 1000);
    const { rerender } = render(
      <VstParametersDialog
        open
        params={firstCatalog}
        loading={false}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onParamChange={vi.fn()}
      />
    );

    fireEvent.click(screen.getByRole("button", { name: /common\.loading/ }));
    expect(screen.getByRole("slider", { name: "Param 105" })).toBeTruthy();

    rerender(
      <VstParametersDialog
        open
        params={secondCatalog}
        loading={false}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onParamChange={vi.fn()}
      />
    );
    expect(screen.queryByRole("slider", { name: "Param 105" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /common\.loading/ }));
    expect(screen.getByRole("slider", { name: "Param 105" })).toBeTruthy();

    rerender(
      <VstParametersDialog
        open={false}
        params={secondCatalog}
        loading={false}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onParamChange={vi.fn()}
      />
    );
    rerender(
      <VstParametersDialog
        open
        params={secondCatalog}
        loading={false}
        t={(key) => key}
        onOpenChange={vi.fn()}
        onParamChange={vi.fn()}
      />
    );
    expect(screen.queryByRole("slider", { name: "Param 105" })).toBeNull();
  });
});
