// Plain-word labels for CleanupAuthority.tla, for the pstack /statechart skill.
// Instants are small integers. A clock above `now` has not started.

const names = (v) => Object.keys(v.dPc).sort();
const started = (v, t) => t <= v.now;
const list = (xs) => [...xs].sort().join(",");

const dispositionWords = {
  Clean: "clean",
  Permitted: "cleanup permitted after earlier interruptions",
  Skipped: "cleanup skipped after earlier interruptions",
  FailedPermitted: "failed, cleanup permitted",
  Unsettled: "unsettled",
};

const outcomeWords = {
  Clean: "Clean",
  CleanedUp: "CleanedUpAfterEarlierInterruptions",
  Skipped: "CleanupSkippedAfterEarlierInterruptions",
  Failed: "Failed",
};

const runtime = (v, m) => {
  const parts = [];
  if (v.allIntr[m].length > 0) parts.push(`callback interrupted at ${list(v.allIntr[m])}`);
  if (v.nPc[m] === "reported") {
    parts.push(`reported ${dispositionWords[v.nDisp[m].kind]}`);
  } else if (started(v, v.nStarted[m])) {
    parts.push(`stopping since ${v.nStarted[m]}`);
  } else {
    parts.push("running");
  }
  if (v.dPc[m] === "finished") parts.push("settlement published");
  if (v.wPc[m] === "finished") parts.push(`task ${v.wOut[m]}, join pending`);
  if (v.wPc[m] === "joined") parts.push(`task ${v.wOut[m]}, join observed`);
  return `${m}: ${parts.join(", ")}`;
};

const phase = (v) => {
  if (v.cPc === "running") return started(v, v.clock) ? "Stop requested" : "Running";
  if (v.cPc === "draining") {
    return v.checking ? "Draining, checking whether support can stop" : "Draining";
  }
  if (v.cPc === "cancel") return "Cancelling";
  if (v.cPc === "reap") return "Collecting direct joins after abort requests";
  if (v.cPc === "freeze") return "Capturing managed outcomes";
  if (v.cPc === "frozen") return "Managed outcomes reconciled";
  const finalizers = { succeeded: "ran", failed: "ran and failed", skipped: "skipped" };
  return `Stopped: ${outcomeWords[v.outcome]}, finalizers ${finalizers[v.cleanup]}`;
};

export const title = "Shutdown cleanup authority after callback interruptions";

export const state = (v) => {
  const clock = started(v, v.clock) ? `stop clock ${v.clock}` : "no stop clock";
  const support = v.supportEarly ? ", support admission closed during drain" : "";
  return [
    `${phase(v)} (time ${v.now}, ${clock}${support})`,
    ...(v.supportTask === "unsampled" ? [] : [`support task ${v.supportTask}`]),
    ...names(v).map((m) => runtime(v, m)),
  ].join(" | ");
};

const changed = (from, to, ...fields) =>
  names(from).find((m) =>
    fields.some((f) => JSON.stringify(from[f][m]) !== JSON.stringify(to[f][m])),
  ) ?? "a runtime";

const perRuntime = {
  CallbackInterrupted: (m) => `a job callback of ${m} is interrupted`,
  NativeStopsOnItsOwn: (m) => `runtime ${m} begins stopping on its own`,
  NativeSnapshots: (m) => `runtime ${m} captures interruption evidence and its enclosing clock`,
  NativeClassifies: (m) => `runtime ${m} classifies its report with the current enclosing clock`,
  DriveLeavesWait: (m) => `the driver of ${m} wakes`,
  DriveRequestsDrain: (m) => `the driver of ${m} requests drain and reads the stop clock`,
  DriveCallsNativeStop: (m) => `the driver of ${m} tells its runtime to stop`,
  DrivePublishesNativeClock: (m) => `the driver of ${m} publishes its runtime's stop time`,
  DriveSeesEarlierClock: (m) => `the driver of ${m} sees an earlier stop clock`,
  DriveFinishes: (m) => `the settlement of ${m} is published`,
  WrapperReturns: (m) => `the task of ${m} exits`,
  WrapperJoinObserved: (m) => `the supervisor collects the join of ${m}`,
  WrapperCancelled: (m) => `the task of ${m} finishes by cancellation`,
  SupportCheckReads: (m) => `the supervisor reads the settlement of ${m}`,
  FreezeCaptures: (m) => `the supervisor captures the outcome of ${m}`,
};

const fieldsOf = {
  CallbackInterrupted: ["allIntr", "prior", "stopFail"],
  NativeStopsOnItsOwn: ["nStarted"],
  NativeSnapshots: ["nPc"],
  NativeClassifies: ["nPc"],
  DriveLeavesWait: ["dPc"],
  DriveRequestsDrain: ["dPc"],
  DriveCallsNativeStop: ["dPc"],
  DrivePublishesNativeClock: ["dPc"],
  DriveSeesEarlierClock: ["dPc"],
  DriveFinishes: ["dPc"],
  WrapperReturns: ["wPc"],
  WrapperJoinObserved: ["wPc"],
  WrapperCancelled: ["wPc"],
};

const global = {
  Tick: "time passes",
  ShutdownRequested: "the application requests shutdown",
  CoordinatorStartsDrain: "the supervisor starts draining",
  SupportCheckBegins: "the supervisor starts checking whether support can stop",
  DrainPhaseEnds: "the drain allowance ends",
  SupportReturns: "the support task returns",
  SupportCancelled: "the support task finishes by cancellation",
  SupportJoinObserved: "the supervisor collects the support task join",
  DirectTasksFrozen: "the supervisor closes direct join collection",
  UnfinishedWrappersAborted: "the cancel allowance ends and the supervisor requests abort for unfinished tasks",
  FreezeReconciles: "the supervisor reconciles every captured outcome with one stop clock",
  FinalizersDecided: "the supervisor decides whether to run finalizers",
};

export const step = (action, from, to) => {
  if (action === "Done") return null;
  if (global[action]) return global[action];
  const label = perRuntime[action];
  if (!label) return action;
  if (action === "SupportCheckReads" || action === "FreezeCaptures") {
    const removed = from.toSnap.filter((m) => !to.toSnap.includes(m));
    return label(removed.length === 1 ? removed[0] : "a runtime");
  }
  return label(changed(from, to, ...fieldsOf[action]));
};
