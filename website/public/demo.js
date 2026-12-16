// The sample is event-driven. Pausing mid-task never costs the visitor a lease.
export const threads = [
  {
    number: 1, title: "Sort the next trains first", agent: "finch",
    file: "src/sort.ts", tests: 8, commit: "a37bd01",
    branch: "slateyard/1-01KCTBXNJSM9R4P49MRWJG3ZQY",
    detail: "Sort by departure, keeping trains with the same time in their original order.",
  },
  {
    number: 2, title: "Hide seconds on the clock", agent: "kite",
    file: "src/time.ts", tests: 6, commit: "72ce9f3",
    branch: "slateyard/2-01KCTBXSQQPDBDTPT4D35N7JBE",
    detail: "Show only the hour and minute so passengers can read the board at a glance.",
  },
];

export function start() {
  return { claims: [], format: null, done: false };
}

export function advance(state, action, value) {
  if (state.done) return state;
  if (action === "assign" && threads.some((t) => t.agent === value) && !state.claims.includes(value))
    return { ...state, claims: [...state.claims, value] };
  if (action === "answer" && state.claims.length === threads.length && !state.format && ["12h", "24h"].includes(value))
    return { ...state, format: value };
  if (action === "complete" && state.format) return { ...state, done: true };
  return state;
}

const trains = [
  ["14:38:00", "Bamberg", 3],
  ["14:05:00", "Ansbach", 8],
  ["14:22:00", "Roth", 4],
];

export function departures(state, change = "both") {
  if (!state.format || change === "main") return trains;
  const rows = change === "kite" ? trains : [...trains].sort(([a], [b]) => a.localeCompare(b));
  if (change === "finch") return rows;
  return rows.map(([time, ...train]) => {
    const [hour, minute] = time.split(":");
    const display = state.format === "12h"
      ? `${Number(hour) % 12 || 12}:${minute} ${Number(hour) >= 12 ? "PM" : "AM"}`
      : `${hour}:${minute}`;
    return [display, ...train];
  });
}
