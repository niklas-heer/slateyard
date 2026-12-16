import { threads, start, advance, departures } from "./demo.js";

const one = (selector) => document.querySelector(selector);
const sent = new Set();

function count(action) {
  if (location.origin !== "https://slateyard.nheer.io" ||
      document.visibilityState !== "visible" || navigator.doNotTrack === "1" ||
      navigator.globalPrivacyControl || navigator.webdriver || sent.has(action)) return;
  sent.add(action);
  fetch("/_events/" + action, {
    method: "POST", headers: { "X-Site-Event": "1" }, keepalive: true,
    credentials: "omit", referrerPolicy: "no-referrer", redirect: "error",
  }).catch(() => {});
}

document.addEventListener("visibilitychange", () => count("view"));
count("view");
for (const link of document.querySelectorAll("[data-event]"))
  link.onclick = () => count(link.dataset.event);

let state = start();

function task({ number, title, agent, file, tests, branch, commit, detail }) {
  const claimed = state.claims.includes(agent);
  const waiting = state.claims.length === 2 && !state.format && agent === "kite";
  const status = !claimed ? "Open" : state.done ? "Done" : state.format ? "Tested" :
    waiting ? "Needs you" : "Working";
  const action = !claimed
    ? `<button data-assign="${agent}">Assign ${agent}<span aria-hidden="true"> →</span></button>`
    : `<span class="holder">${agent}</span>`;
  const line = !claimed ? file : state.done ? `${commit} · ${tests} passed`
    : state.format ? `${tests} tests passed` : waiting ? "Question below" : `Editing ${file}`;
  return `<article class="${agent}">
    <div class="row">
      <span class="tag">dayline#${number}</span>
      <span class="state ${waiting ? "waiting" : ""}">${status}</span>
    </div>
    <h4>${title}</h4>
    <div class="row action"><span class="line">${line}</span>${action}</div>
    <details>
      <summary>${claimed ? "Inspect worktree" : "Task details"}</summary>
      <p>${detail}</p>
      ${claimed ? `<p>Branch <code>${branch}</code></p>
        <p>File <code>${file}</code> · ${state.done ? "Lease released" : "20 minute lease"}</p>
        <code>slateyard claim ${number} --agent ${agent}</code>` : ""}
    </details>
  </article>`;
}

function events() {
  const feed = [["open", "You opened two tasks in dayline."]];
  for (const agent of state.claims) {
    const { number } = threads.find((t) => t.agent === agent);
    feed.push(["claim", `${agent} claimed #${number} in a new worktree.`]);
  }
  if (state.claims.length === 2) feed.push(["question", "kite asked about the clock."]);
  if (state.format) {
    feed.push(["note", `You chose ${state.format === "12h" ? "12-hour" : "24-hour"} time.`]);
    feed.push(["status", "finch sorted the trains. 8 tests passed."]);
    feed.push(["status", "kite shortened the times. 6 tests passed."]);
  }
  if (state.done) feed.push(["handoff", "Both tasks closed. Main is unchanged."]);
  return feed;
}

function render() {
  const step = state.done ? 4 : state.format ? 3 : state.claims.length;
  const prompts = [
    "Assign both agents to fix the station’s departure board.",
    "Assign the other agent to work in parallel.",
    "Answer kite’s question while finch sorts the trains.",
    "Check the preview, then finish the tasks to release both leases.",
    "Both tasks are done. Compare the changes in the preview.",
  ];
  one("#step").textContent = state.done ? "Done" : `Step ${step + 1} / 4`;
  one("#instruction").textContent = prompts[step];
  const leases = state.done ? 0 : state.claims.length;
  one("#leases").textContent = `${leases} active lease${leases === 1 ? "" : "s"}`;
  one("#tasks").innerHTML = threads.map(task).join("");
  one("#question").hidden = step !== 2;
  one("#finish").hidden = step !== 3;
  one("#done").hidden = !state.done;
  one("#compare").hidden = !state.format;
  compare(state.format ? "both" : "main");
  const feed = events();
  one("#sequence").textContent = `${feed.length} event${feed.length === 1 ? "" : "s"}`;
  one("#feed").innerHTML = feed.reverse().map(([kind, text]) =>
    `<li><span class="${kind}">${kind}</span>${text}</li>`).join("");
}

function compare(change) {
  const labels = { main: "main", finch: "Sorted", kite: "New clock", both: "Both changes" };
  one("#revision").textContent = labels[change];
  for (const button of document.querySelectorAll("[data-change]"))
    button.setAttribute("aria-pressed", String(button.dataset.change === change));
  one("#times").innerHTML = departures(state, change).map((train) =>
    "<tr>" + train.map((value) => `<td>${value}</td>`).join("") + "</tr>").join("");
}

for (const button of document.querySelectorAll("[data-change]"))
  button.onclick = () => compare(button.dataset.change);

function act(action, value) {
  const next = action === "reset" ? start() : advance(state, action, value);
  if (state === next) return;
  state = next;
  render();
  if (action !== "reset") count(action);
  const target = one("[data-assign]") || (state.done ? one("#replay") :
    state.format ? one("#finish") : one("[data-answer]"));
  target.focus({ preventScroll: true });
  const area = state.format ? one("#demo") : target.closest("article, #question");
  if (area.getBoundingClientRect().top < 0 || area.getBoundingClientRect().bottom > innerHeight)
    (state.format && area.offsetHeight > innerHeight ? target : area).scrollIntoView({ block: "center" });
}

one("#tasks").onclick = (event) => {
  const button = event.target.closest("[data-assign]");
  if (button) act("assign", button.dataset.assign);
};
for (const button of document.querySelectorAll("[data-answer]"))
  button.onclick = () => act("answer", button.dataset.answer);
one("#finish").onclick = () => act("complete");
one("#restart").onclick = one("#replay").onclick = () => act("reset");
render();
one("#board").hidden = one("#restart").hidden = false;

const descriptions = {
  overview: "Slateyard Overview showing active leases across four projects",
  thread: "Thread with status, result, handoff and a question with answer buttons",
  automations: "Automation scripts with a Lua editor and a dry run option",
  stats: "Activity by project, agent and day over two weeks",
};
for (const button of document.querySelectorAll("[data-image]")) {
  button.onclick = () => {
    const name = button.dataset.image;
    one("#screens [aria-pressed=true]").setAttribute("aria-pressed", "false");
    button.setAttribute("aria-pressed", "true");
    one("#screenshot img").alt = descriptions[name];
    one("#screenshot img").src = one("#screenshot").href = "/screenshot-" + name + ".png";
  };
}
one("#screens").hidden = false;

one("#copy").hidden = false;
one("#copy").onclick = async () => {
  const code = one("#source");
  try {
    await navigator.clipboard.writeText(code.textContent);
    one("#copied").textContent = "Commands copied.";
    count("install");
  } catch {
    const range = document.createRange();
    range.selectNodeContents(code);
    getSelection().removeAllRanges();
    getSelection().addRange(range);
    one("#copied").textContent = "Use your device’s Copy command on the selected text.";
  }
};
