/** Chart labels for /statechart over RevisionGuard.tla */

export const title = "Flags RevisionGuard under restore";

export const state = (v: {
  head: number | bigint;
  rowVersion: number | bigint;
  rowValue: string;
  lastOutcome: string;
  epoch: number | bigint;
}) => {
  const head = Number(v.head);
  const row = Number(v.rowVersion);
  const epoch = Number(v.epoch);
  const served =
    v.rowValue === "null" ? "absent" : `serving ${v.rowValue} @${row}`;
  const outcome =
    v.lastOutcome === "none"
      ? "idle"
      : v.lastOutcome.replaceAll("_", " ");
  return [
    epoch === 0 ? "original history" : `after restore ${epoch}`,
    `head ${head}, ${served}`,
    outcome,
  ];
};

export const group = (v: { lastOutcome: string; epoch: number | bigint }) => {
  if (v.lastOutcome === "written") return "committed";
  if (
    v.lastOutcome === "revision_history_mismatch" ||
    v.lastOutcome === "revision_mismatch" ||
    v.lastOutcome === "revision_above_head"
  ) {
    return "refused";
  }
  if (v.lastOutcome === "unchanged") return "noop";
  return Number(v.epoch) === 0 ? "original" : "restored";
};

export const colors = {
  original: "blue",
  restored: "teal",
  committed: "yellow",
  refused: "orange",
  noop: "tan",
};

export const step = (
  action: string,
  _from: unknown,
  _to: unknown,
): string | null => {
  if (action === "WriteInitialAction" || action.startsWith("WriteInitial")) {
    return "write with Initial guard";
  }
  if (action === "WriteAtAction" || action.startsWith("WriteAt")) {
    return "write with At(write-id) guard";
  }
  if (action === "RestoreAlternateHistory") {
    return "restore a history that reuses counters";
  }
  if (action === "Done") return null;
  return action;
};
