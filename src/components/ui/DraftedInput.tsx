import { useState } from "react";
import type { ComponentProps } from "react";
import { Input } from "./Input";

type BaseInputProps = Omit<ComponentProps<typeof Input>, "value" | "onChange" | "onBlur" | "onKeyDown">;

type DraftTextInputProps = BaseInputProps & {
  value: string;
  trimOnCommit?: boolean;
  onCommit: (next: string) => void;
};

export function DraftTextInput({ value, trimOnCommit = true, onCommit, ...props }: DraftTextInputProps) {
  const [draft, setDraft] = useState<string | null>(null);

  const commit = (raw: string | null) => {
    if (raw === null) return;
    const next = trimOnCommit ? raw.trim() : raw;
    setDraft(null);
    if (next !== value) {
      onCommit(next);
    }
  };

  return (
    <Input
      {...props}
      value={draft ?? value}
      onChange={(event) => setDraft(event.target.value)}
      onBlur={() => commit(draft)}
      onKeyDown={(event) => {
        if (event.key === "Enter") {
          commit(draft);
        } else if (event.key === "Escape") {
          setDraft(null);
        }
      }}
    />
  );
}

type DraftNumberInputProps = BaseInputProps & {
  value: number | "";
  onCommit: (raw: string) => void;
};

export function DraftNumberInput({ value, onCommit, ...props }: DraftNumberInputProps) {
  const [draft, setDraft] = useState<string | null>(null);

  const commit = (raw: string | null) => {
    if (raw === null) return;
    setDraft(null);
    onCommit(raw);
  };

  return (
    <Input
      {...props}
      type="number"
      value={draft ?? (value === "" ? "" : String(value))}
      onChange={(event) => setDraft(event.target.value)}
      onBlur={() => commit(draft)}
      onKeyDown={(event) => {
        if (event.key === "Enter") {
          commit(draft);
        } else if (event.key === "Escape") {
          setDraft(null);
        }
      }}
    />
  );
}
