type PendingParameter = {
  owner: object;
  value: number;
  onError: (error: unknown) => void;
};

// Shared by controller instances so navigation cannot let older edits overtake
// newer ones. Only the latest unsent value for each parameter is retained.
export function createVstParameterQueue(send: (index: number, value: number) => Promise<void>) {
  const pending = new Map<number, PendingParameter>();
  const cancelledOwners = new WeakMap<object, number>();
  let inFlight = false;
  let target: string | undefined;
  let targetRevision = 0;
  let inFlightEntry: { owner: object; cancelled: boolean } | null = null;

  const ownerRev = (owner: object) => cancelledOwners.get(owner) ?? 0;

  async function drain() {
    if (inFlight) return;
    inFlight = true;
    try {
      while (pending.size > 0) {
        const next = pending.entries().next().value;
        if (!next) break;
        const [index, entry] = next;
        pending.delete(index);
        const revision = targetRevision;
        const capturedOwnerRev = ownerRev(entry.owner);
        const entryState = { owner: entry.owner, cancelled: false };
        inFlightEntry = entryState;
        try {
          await send(index, entry.value);
        } catch (error) {
          if (
            revision === targetRevision &&
            !entryState.cancelled &&
            ownerRev(entry.owner) === capturedOwnerRev
          ) {
            entry.onError(error);
          }
        } finally {
          inFlightEntry = null;
        }
      }
    } finally {
      inFlight = false;
    }
  }

  return {
    setTarget(next: string) {
      if (target !== next) {
        pending.clear();
        targetRevision += 1;
        if (inFlightEntry) {
          inFlightEntry.cancelled = true;
        }
      }
      target = next;
    },
    cancel(owner: object) {
      cancelledOwners.set(owner, ownerRev(owner) + 1);
      if (inFlightEntry?.owner === owner) {
        inFlightEntry.cancelled = true;
      }
      for (const [index, entry] of pending) {
        if (entry.owner === owner) pending.delete(index);
      }
    },
    enqueue(owner: object, index: number, value: number, onError: PendingParameter["onError"]) {
      pending.set(index, { owner, value, onError });
      void drain();
    },
  };
}
