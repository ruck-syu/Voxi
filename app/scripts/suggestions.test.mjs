import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { GLOBAL_COMMANDS, SCOPED_COMMANDS, hasSuggestionMatch, suggestCommands } from "../src/suggestions.ts";

const examples = JSON.parse(readFileSync(new URL("../src/examples.json", import.meta.url), "utf8"));
const finder = { fromFinder: true, hasScope: true };
const global = { fromFinder: false, hasScope: false, fallback: examples.slice(0, 4) };

test("a Finder selection gets commands about these files first", () => {
  assert.deepEqual(suggestCommands("archive my pics please", finder).slice(0, 2), ["zip these photos", "zip these files"]);
  assert.equal(suggestCommands("combine these photos into a document pdf", finder)[0], "create a pdf using these images");
  assert.equal(suggestCommands("put them over in documents", finder)[0], "move these files to Documents");
  for (const text of ["bundle up", "make pdf", "transfer these"]) {
    assert.ok(SCOPED_COMMANDS.includes(suggestCommands(text, finder)[0]), text);
  }
  for (const text of ["trash", "delete", "rename", "zip", "sort", "how big", "wibble", ""]) {
    for (const options of [finder, { fromFinder: false, hasScope: true }]) {
      const out = suggestCommands(text, options);
      assert.ok(out.length >= 1 && out.length <= 4, text);
      assert.ok(out.every((s) => SCOPED_COMMANDS.includes(s)), `${text}: ${JSON.stringify(out)}`);
    }
  }
});

test("a results list counts as a scope too", () => {
  assert.equal(suggestCommands("erase all of those", { fromFinder: false, hasScope: true })[0], "trash these files");
});

test("global phrasing gets matching named commands", () => {
  const top = (text) => suggestCommands(text, global)[0];
  assert.equal(top("compress the Project folder"), "zip Project into Project.zip");
  assert.equal(top("join the pdfs together, merge them"), "merge PDFs in Documents into combined.pdf");
  assert.equal(top("shrink my photos resize"), "resize images in Desktop to 1200 px");
  assert.ok(suggestCommands("rename my files", global).every((s) => /prefix|replace|number|lowercase/i.test(s)));
  assert.match(top("bin the junk"), /^(delete|clean up) /);
  assert.equal(top("organise Downloads"), "sort Downloads by type");
  assert.equal(top("revert that"), "undo last");
  for (const text of ["compress", "merge", "photos", "rename", "trash", "sort"]) {
    for (const s of suggestCommands(text, global)) assert.ok(GLOBAL_COMMANDS.includes(s), `${text}: ${s}`);
  }
});

test("unrelated text falls back to the usual examples", () => {
  assert.equal(hasSuggestionMatch("wibble the frobnicator"), false);
  assert.deepEqual(suggestCommands("wibble the frobnicator", global), examples.slice(0, 4));
  assert.deepEqual(suggestCommands("", finder), SCOPED_COMMANDS.slice(0, 4));
  assert.deepEqual(suggestCommands("???", { fromFinder: false, hasScope: false }), GLOBAL_COMMANDS.slice(0, 4));
});

test("output is at most four distinct commands", () => {
  for (const text of ["zip pdf photo move copy trash rename sort folder list undo", "photos photos photos", "x"]) {
    for (const options of [finder, global]) {
      const out = suggestCommands(text, options);
      assert.ok(out.length >= 1 && out.length <= 4, text);
      assert.equal(new Set(out).size, out.length, text);
    }
  }
  assert.equal(suggestCommands("a", { ...global, fallback: ["undo last", "undo last", "how big is Downloads"] }).length, 2);
});
