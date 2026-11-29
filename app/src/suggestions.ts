/** Context-aware suggestions for a command Voxi didn't understand. Pure and
 *  dependency-free: it only picks from curated commands the rule parser
 *  accepts, so a clicked suggestion always parses (checked against
 *  `scope::prepare` and `parse::parse` in `lib_tests::examples`). */

import catalog from "./suggestions.json" with { type: "json" };

type Intent = "zip" | "unzip" | "pdf" | "image" | "move" | "copy" | "trash" | "rename" | "sort" | "folder" | "read" | "undo";
type Candidate = { text: string; intents: readonly Intent[] };

/** Words that point at an intent. Plural "s" is stripped before lookup. */
const WORDS: Record<Intent, readonly string[]> = {
  zip: ["zip", "archive", "compress", "bundle", "pack"],
  unzip: ["unzip", "extract", "unpack", "decompress", "unarchive"],
  pdf: ["pdf", "merge", "combine", "split", "page"],
  image: ["photo", "image", "pic", "picture", "heic", "png", "jpg", "jpeg", "screenshot", "convert", "resize"],
  move: ["move", "put", "transfer", "shift", "send"],
  copy: ["copy", "duplicate", "backup"],
  trash: ["delete", "trash", "remove", "clean", "bin", "erase"],
  rename: ["rename", "prefix", "number", "lowercase", "replace"],
  sort: ["sort", "organize", "organise", "group"],
  folder: ["folder", "directory", "mkdir"],
  read: ["list", "show", "find", "count", "how", "size", "big", "duplicate"],
  undo: ["undo", "revert"],
};

const INTENT_OF = new Map<string, Intent[]>();
for (const [intent, words] of Object.entries(WORDS) as [Intent, readonly string[]][]) {
  for (const word of words) INTENT_OF.set(word, [...(INTENT_OF.get(word) ?? []), intent]);
}

/** Commands that act on a Finder selection or listed results. */
const SCOPED: readonly Candidate[] = catalog.scoped as readonly Candidate[];

/** Commands that name their own files and folders. */
const GLOBAL: readonly Candidate[] = catalog.global as readonly Candidate[];

export const SCOPED_COMMANDS: readonly string[] = SCOPED.map((c) => c.text);
export const GLOBAL_COMMANDS: readonly string[] = GLOBAL.map((c) => c.text);

const MAX = 4;

/** Words that name what to act on rather than the action: they count less. */
const OBJECT_WORDS = new Set(["photo", "image", "pic", "picture", "heic", "png", "jpg", "jpeg", "screenshot", "page", "folder", "directory", "how"]);
/** Words too common to tell two candidates apart. */
const FILLER = new Set(["these", "those", "them", "file", "files", "into", "from", "with", "that", "this", "please", "want"]);

const words = (text: string) => text.toLowerCase().split(/[^a-z0-9]+/).map((w) => w.replace(/s$/, "")).filter((w) => w.length > 2 && !FILLER.has(w));

/** How strongly `text` points at each intent; action words count double. */
function intentHits(text: string): Map<Intent, number> {
  const hits = new Map<Intent, number>();
  for (const raw of text.toLowerCase().split(/[^a-z0-9]+/)) {
    const word = [raw, raw.replace(/s$/, ""), raw.replace(/es$/, "")].find((w) => INTENT_OF.has(w));
    if (!word) continue;
    const weight = OBJECT_WORDS.has(word) ? 1 : 2;
    for (const intent of INTENT_OF.get(word) ?? []) hits.set(intent, (hits.get(intent) ?? 0) + weight);
  }
  return hits;
}

/** Candidates that share an intent with the text, best first (stable). A
 *  candidate repeating the text's own words (a folder, "resize") breaks ties. */
function ranked(pool: readonly Candidate[], text: string, hits: Map<Intent, number>): string[] {
  const said = new Set(words(text));
  return pool
    .map((c, i) => ({ c, i, score: c.intents.reduce((sum, intent) => sum + (hits.get(intent) ?? 0), 0) }))
    .filter(({ score }) => score > 0)
    .map(({ c, i, score }) => ({ text: c.text, i, score: score + words(c.text).filter((w) => said.has(w)).length }))
    .sort((a, b) => b.score - a.score || a.i - b.i)
    .map((c) => c.text);
}

/** Whether any word of the missed text points at a known kind of command. */
export function hasSuggestionMatch(missedText: string): boolean {
  return intentHits(missedText).size > 0;
}

/** Up to four commands to try instead of `missedText`. With a Finder
 *  selection or results list, only commands about "these files" are offered
 *  so a suggestion never discards the active selection; otherwise matched
 *  global commands or `fallback` are shown. */
export function suggestCommands(
  missedText: string,
  options: { fromFinder: boolean; hasScope: boolean; fallback?: readonly string[] },
): string[] {
  const scoped = options.fromFinder || options.hasScope;
  const hits = intentHits(missedText);
  const picks = scoped
    ? [...(hits.size > 0 ? ranked(SCOPED, missedText, hits) : []), ...SCOPED_COMMANDS]
    : hits.size === 0
      ? options.fallback ?? GLOBAL_COMMANDS
      : ranked(GLOBAL, missedText, hits);
  return [...new Set(picks)].slice(0, MAX);
}
