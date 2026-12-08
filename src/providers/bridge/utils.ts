import type { AppConfig, DeepPartial } from "../../api";
import { normalizeDeveloperConfig } from "../../developer-mode";

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function mergeValue<T>(current: T, patch: DeepPartial<T>): T {
  if (patch === undefined) {
    return current;
  }
  if (Array.isArray(patch)) {
    return patch as T;
  }
  if (isPlainObject(current) && isPlainObject(patch)) {
    const next: Record<string, unknown> = { ...current };
    for (const [key, value] of Object.entries(patch)) {
      if (key === "__proto__" || key === "constructor" || key === "prototype") {
        continue;
      }
      const base = Object.prototype.hasOwnProperty.call(current, key)
        ? (current as Record<string, unknown>)[key]
        : undefined;
      next[key] = mergeValue(base, value as never);
    }
    return next as T;
  }
  return patch as T;
}

export function mergeConfig(config: AppConfig, patch: DeepPartial<AppConfig>): AppConfig {
  const next = mergeValue(config, patch);
  if (patch.audio?.vstEqByPlugin !== undefined) {
    next.audio.vstEqByPlugin = patch.audio.vstEqByPlugin as AppConfig["audio"]["vstEqByPlugin"];
  }
  return normalizeDeveloperConfig(next);
}
