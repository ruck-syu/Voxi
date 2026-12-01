import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import ts from "typescript";
import textCases from "../../.github/scripts/fixtures/wrong-result-text.mjs";
import { maxCommand, maxNote, reportFields, sanitizeWrongReport } from "../src/wrong-report.ts";

const { version: appVersion } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
const sanitize = (command, outcome, note) => sanitizeWrongReport(command, outcome, note, appVersion);

test("the public report keeps only the typed text and allowlisted plan counts", () => {
  const outcome = {
    status: "plan",
    id: 7,
    title: "Move report.pdf into /Users/alex/Documents",
    warnings: ["~/Private/annual-report.pdf already exists"],
    items: [{ kind: "move", primary: "report.pdf", detail: "/Users/alex/Documents", note: "annual-report.pdf" }],
    actionCounts: { move: 32, images_to_pdf: 1, "/Users/alex/Secret": 8, "invoice.pdf": 3, zip: "private.zip", unzip: -1 },
    searchStats: { visited: 4, lastPath: "/Users/alex/Private" },
  };
  assert.deepEqual(sanitize("move PDFs to Documents", outcome, "Leave old copies"), {
    command: "move PDFs to Documents",
    outcome: "plan",
    actions: [{ kind: "images_to_pdf", count: 1 }, { kind: "move", count: 32 }],
    note: "Leave old copies",
    appVersion,
  });
});

test("problem and info messages, result summaries and forged statuses cannot leak", () => {
  for (const outcome of [
    { status: "info", rows: [{ name: "passwords.txt" }], actionCounts: { move: 3 } },
    { status: "problem", message: "Missing /Users/alex/Secrets" },
    { status: "done", summary: "Moved secret.png", error: "~/Photos" },
    { status: "/Users/alex" },
  ]) {
    const expected = outcome.status.startsWith("/") ? "problem" : outcome.status;
    assert.deepEqual(sanitize("move PDFs", outcome, ""), {
      command: "move PDFs", outcome: expected, actions: [], note: "", appVersion,
    });
  }
});

test("the public copy rejects path-like text and out-of-bounds fields before sending", () => {
  const outcome = { status: "not_understood" };
  for (const text of [
    "/Users/alex/Secret", "~/Downloads", "C:\\Users\\alex", "../draft", "nested/folder",
    "%2FUsers%2Falex", "／Users／alex", "secrets.txt", ".ssh", "@alex", "line\nbreak",
  ]) {
    assert.ok(sanitize(text, outcome, "").error, text);
    assert.ok(sanitize("sort downloads", outcome, text).error, text);
  }
  assert.ok(sanitize(" ", outcome, "").error);
  assert.ok(sanitize("x".repeat(301), outcome, "").error);
  assert.ok(sanitize("sort downloads", outcome, "x".repeat(501)).error);
});

test("the public copy rejects unsafe text in either field before sending", () => {
  const outcome = { status: "plan" };
  for (const text of textCases.rejected) {
    const result = sanitize(text, outcome, text);
    assert.match(result.error, /^Remove .+ from the command\.$/, JSON.stringify(text));
    assert.equal(result.fields.command, result.error);
    assert.match(result.fields.note, /^Remove .+ from the note\.$/, JSON.stringify(text));
    assert.equal(sanitize("sort Downloads", outcome, text).error, result.fields.note);
  }
});

test("the public copy uses exactly the validated canonical text", () => {
  const accepted = [...textCases.accepted.map((text) => [text, text]), ...textCases.canonical];
  for (const [text, expected] of accepted) {
    const result = sanitize(text, { status: "plan" }, text);
    assert.equal(result.command, expected);
    assert.equal(result.note, expected);
  }
  for (const note of ["    ", "\u00a0"]) {
    assert.equal(sanitize("move PDFs", { status: "plan" }, note).note, "");
  }
});

test("the public copy describes what to remove from each field", () => {
  const outcome = { status: "plan" };
  const result = sanitize("report.pdf", outcome, "a/b");
  assert.deepEqual(result.fields, {
    command: "Remove file names, extensions and periods before the end from the command.",
    note: "Remove paths from the note.",
  });
  assert.equal(sanitize("evil. com", outcome, "").error, "Remove links or host names from the command.");
  assert.equal(sanitize("move PDFs", outcome, "@alex").error, "Remove the unsupported character “@” from the note.");
  assert.equal(sanitize("move PDFs", outcome, "file;name").error, "Remove the unsupported character “;” from the note.");
  assert.equal(sanitize("move PDFs", outcome, "Note: leave copies").error, "Remove the unsupported character “:” from the note.");
  assert.equal(sanitize("sort PDFs\nmove them", outcome, "").error, "Remove line breaks from the command.");
  assert.equal(sanitize("move PDFs", outcome, "a\tb").error, "Remove tabs from the note.");
});

const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
const { outputText: reportFlow } = ts.transpileModule([
  app.slice(app.indexOf("type FeedbackMode"), app.indexOf("function CommandRequestRow")),
  app.slice(app.indexOf("function reportOutcome"), app.indexOf("/** One offer to learn")),
].join("\n"), { compilerOptions: { jsx: ts.JsxEmit.React, target: ts.ScriptTarget.ESNext } });

function reportRow(api) {
  const phase = {
    k: "outcome",
    outcome: { status: "info", title: "PDFs", summary: "Found a PDF", total: 1, rows: [{ name: "private.pdf" }] },
    searchStats: { visited: 12 },
  };
  const props = { command: "find private.pdf", phase, reviewing: false, beginOperation: () => () => {},
    onReviewing: (reviewing) => { props.reviewing = reviewing; } };
  // Execute the real handlers with state retained across renders and mocked Tauri calls.
  const hooks = new Map();
  const frames = [];
  let slots;
  let index;
  let focused;
  const slot = (initial) => {
    index += 1;
    return slots[index] ??= { current: initial };
  };
  const { ReportRow } = runInNewContext(`${reportFlow}\n({ ReportRow })`, {
    React: { createElement: (type, attrs, ...children) => ({ type, attrs, children }) },
    useState: (initial) => {
      const state = slot(initial);
      return [state.current, (next) => { state.current = typeof next === "function" ? next(state.current) : next; }];
    },
    useRef: slot,
    useEffect: (effect) => slot(effect()),
    useLayoutEffect: () => {},
    useCallback: (callback) => callback,
    window: { addEventListener() {}, removeEventListener() {} },
    requestAnimationFrame: (callback) => frames.push(callback),
    errorMessage: String,
    maxCommand, maxNote, reportFields, sanitizeWrongReport, appVersion, api,
  });
  return () => {
    const nodes = [];
    const visit = (node) => {
      if (!node?.type) return;
      if (typeof node.type === "function") {
        if (!hooks.has(node.type)) hooks.set(node.type, []);
        slots = hooks.get(node.type);
        index = 0;
        visit(node.type(node.attrs));
        return;
      }
      nodes.push(node);
      if (node.attrs?.ref) node.attrs.ref.current = { focus: () => { focused = node.attrs.id ?? node.attrs.role; } };
      node.children.forEach(visit);
    };
    visit({ type: ReportRow, attrs: props });
    frames.splice(0).forEach((callback) => callback());
    return {
      button: (label) => nodes.find((n) => n.type === "button" && n.children.includes(label))?.attrs,
      field: (name) => nodes.find((n) => n.attrs?.name === name)?.attrs,
      submit: () => nodes.find((n) => n.type === "form").attrs.onSubmit({ preventDefault() {} }),
      status: nodes.find((n) => n.attrs?.role === "status")?.children[0],
      alert: nodes.find((n) => n.attrs?.role === "alert")?.children.at(-1),
      focused,
    };
  };
}

const settle = () => new Promise(setImmediate);

test("Wrong result opens the public review and sends only after the normalized copy is confirmed", async () => {
  const calls = { sent: [], saved: [] };
  const render = reportRow({
    sendWrongResult: async (report) => { calls.sent.push(report); return { status: "sent" }; },
    reportWrong: async (...args) => { calls.saved.push(args); },
  });
  render().button("Wrong result?").onClick();
  const review = render();
  assert.equal(review.field("command").value, "find private.pdf");
  assert.equal(review.field("note").value, "");
  assert.equal(review.button("Save on this Mac instead"), undefined);
  review.submit();
  assert.equal(render().field("command")["aria-invalid"], true);
  render().field("command").onChange({ target: { value: "find PDFs" } });
  render().field("note").onChange({ target: { value: " Check subfolders " } });
  render().submit();
  assert.deepEqual(calls, { sent: [], saved: [] });
  assert.equal(render().focused, "wrong-report-note");
  assert.equal(render().field("note").value, "Check subfolders");
  const confirmed = render();
  confirmed.submit();
  confirmed.submit();
  await settle();
  assert.deepEqual(calls.sent, [{ command: "find PDFs", outcome: "info", actions: [], note: "Check subfolders", appVersion }]);
  assert.deepEqual(calls.saved, []);
  assert.equal(render().status, "Report sent. Thanks!");
});

test("a failed public send offers an explicit, retryable local save with the original result and note", async () => {
  const saved = [];
  const render = reportRow({
    sendWrongResult: async () => ({ status: "failed", message: "Offline" }),
    reportWrong: async (...args) => {
      saved.push(JSON.parse(JSON.stringify(args)));
      if (saved.length === 1) throw "Couldn't save";
    },
  });
  render().button("Wrong result?").onClick();
  const review = render();
  review.field("command").onChange({ target: { value: "find PDFs" } });
  review.field("note").onChange({ target: { value: "Check subfolders" } });
  render().submit();
  await settle();
  assert.equal(render().alert, "Offline");
  assert.deepEqual(saved, []);
  const fallback = render().button("Save on this Mac instead");
  assert.equal(fallback.type, "button");
  fallback.onClick();
  await settle();
  assert.equal(render().alert, "Couldn't save");
  assert.equal(render().field("note").value, "Check subfolders");
  render().button("Save on this Mac instead").onClick();
  await settle();
  assert.deepEqual(saved[1], [
    "find private.pdf", { status: "info", title: "PDFs", summary: "Found a PDF", total: 1, rows: ["private.pdf"] },
    "Check subfolders", { visited: 12 },
  ]);
  assert.equal(render().status, "Saved on this Mac.");
});
