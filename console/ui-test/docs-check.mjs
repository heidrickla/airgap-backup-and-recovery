// Offline link and gallery check for the Markdown conventions used by Airgap.
import { readFileSync, readdirSync, realpathSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = realpathSync(fileURLToPath(new URL("../..", import.meta.url)));
const gallery = path.join(root, "docs", "images");
const problems = [];
const relative = file => path.relative(root, file).split(path.sep).join("/");
const hidden = new Set(["AGENTS.md", "CLAUDE.md", "target", "node_modules"]);
const blank = text => text.replace(/[^\n]/g, " ");
const lineNumber = (text, index) => text.slice(0, index).split("\n").length;

function* files(directory) {
  for (const entry of readdirSync(directory, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name, "en"))) {
    if (entry.name.startsWith(".") || hidden.has(entry.name)) continue;
    const file = path.join(directory, entry.name);
    if (entry.isDirectory()) yield* files(file);
    else yield file;
  }
}

function markdown(file) {
  let fence;
  let listIndent = 0;
  let paragraph = false;
  return readFileSync(file, "utf8").replace(/\r\n/g, "\n").split("\n").map(line => {
    const content = line.replace(/^(?: {0,3}> ?)+/, "");
    const marker = /^\s*(`{3,}|~{3,})(.*)$/.exec(content);
    if (fence) {
      if (marker && marker[1][0] === fence[0] && marker[1].length >= fence.length && !marker[2].trim()) fence = null;
      return "";
    }
    if (marker && (marker[1][0] === "~" || !marker[2].includes("`"))) {
      fence = marker[1];
      paragraph = false;
      return "";
    }
    const item = /^ {0,3}(?:[-+*]|\d{1,9}[.)])[ \t]+/.exec(content);
    if (item) listIndent = item[0].length;
    else if (content.trim() && !content.startsWith(" ".repeat(listIndent))) listIndent = 0;
    if (!paragraph && /^(?: {4}|\t)/.test(content.slice(listIndent))) return "";
    paragraph = !!content.trim() && !/^ {0,3}(?:#{1,6} |[-=_*]{3,}\s*$)/.test(content);
    return line;
  }).join("\n").replace(/<!--[\s\S]*?-->/g, blank);
}

const codeSpans = /(?<!`)(`+)(?!`)[\s\S]*?(?<!`)\1(?!`)/g;
const slug = title => title
  .replace(/<[^>]+>/g, "")
  .replace(/!?\[([^\]]*)\](?:\([^)]*\)|\[[^\]]*\])/g, "$1")
  .toLowerCase()
  .replace(/[^\p{Letter}\p{Mark}\p{Number} _-]/gu, "")
  .replace(/ /g, "-");

function htmlTags(text) {
  return text.matchAll(/(?<!\\)<[a-z][\w:-]*(?:\s+[^<>]*?)?\s*\/?>/gi);
}

function attributes(tag) {
  return Array.from(tag.matchAll(/\s+([\w:-]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/g),
    ([, key, double, single, plain]) => [key.toLowerCase(), double ?? single ?? plain]);
}

function anchors(file, text) {
  const result = new Map();
  const lines = text.split("\n");
  if (/\.md$/i.test(file)) {
    for (const [index, line] of lines.entries()) {
      const heading = /^ {0,3}#{1,6}(?:[ \t]+(.*)|$)/.exec(line);
      const setext = /^(?: {0,3})(?:=+|-+)\s*$/.test(line) && /^[^#\s<>|]/.test(lines[index - 1] ?? "");
      const title = heading?.[1]?.replace(/[ \t]+#+[ \t]*$/, "") ?? (setext ? lines[index - 1] : "");
      const base = slug(title.trim());
      if (!base) continue;
      // GFM renders repeated headings as title, title-1, title-2, and so on.
      let id = base;
      for (let suffix = 1; result.has(id); suffix++) id = `${base}-${suffix}`;
      result.set(id, (setext ? index : index + 1));
    }
  }
  for (const tag of htmlTags(text.replace(codeSpans, blank))) {
    const hasName = /^<a\b/i.test(tag[0]);
    const explicitIds = new Set(attributes(tag[0])
      .filter(([key]) => key === "id" || (key === "name" && hasName)).map(([, value]) => value));
    const line = lineNumber(text, tag.index);
    for (const id of explicitIds) {
      if (result.has(id)) problems.push(`${relative(file)}:${line}: duplicate anchor #${id} (first on line ${result.get(id)})`);
      else result.set(id, line);
    }
  }
  return result;
}

const referenceKey = text => text.trim().replace(/\s+/g, " ").toLowerCase();
const title = /^(?:[ \t\n]+(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\((?:\\.|[^()\\])*\)))?\s*\)/;

function destination(text, start) {
  let end = start;
  if (text[start] === "<") {
    const wrapped = /^<((?:\\.|[^<>\n])*)>/.exec(text.slice(start));
    return wrapped && { url: wrapped[1], end: start + wrapped[0].length };
  }
  let depth = 0;
  for (; end < text.length && !/\s/.test(text[end]); end++) {
    if (text[end] === "\\" && end + 1 < text.length) end++;
    else if (text[end] === "(") depth++;
    else if (text[end] === ")") {
      if (depth === 0) break;
      depth--;
    }
  }
  return depth === 0 && { url: text.slice(start, end), end };
}

function links(text) {
  const result = [];
  const definitions = new Map();
  const usedDefinitions = new Set();
  // Retain line positions while excluding literal snippets and definition declarations.
  text = text.replace(codeSpans, blank).replace(/^ {0,3}\[([^\[\]\n]+)\]:[ \t]*(.*)$/gm,
    (line, label, rest, index) => {
      const found = destination(rest, 0);
      if (!found?.url) return line;
      const key = referenceKey(label);
      if (!definitions.has(key)) definitions.set(key, { url: found.url, index });
      return blank(line);
    });
  const brackets = /\\[^\n]|\[|\]/g;
  const opens = [];
  for (let match; (match = brackets.exec(text));) {
    if (match[0] === "[") opens.push(match.index);
    if (match[0] !== "]" || !opens.length) continue;
    const open = opens.pop();
    const after = match.index + 1;
    if (text[after] === "(") {
      const start = after + 1 + (text.slice(after + 1).match(/^\s*/)[0].length);
      const found = destination(text, start);
      const close = found && title.exec(text.slice(found.end));
      if (close) {
        result.push({ url: found.url, index: open, used: true });
        brackets.lastIndex = found.end + close[0].length;
        continue;
      }
    }
    const explicit = /^\[([^\[\]\n]*)\]/.exec(text.slice(after));
    const key = referenceKey(explicit?.[1] || text.slice(open + 1, match.index));
    if (definitions.has(key)) {
      usedDefinitions.add(key);
      if (explicit) brackets.lastIndex = after + explicit[0].length;
    }
  }
  for (const [key, link] of definitions) result.push({ ...link, used: usedDefinitions.has(key) });
  for (const match of htmlTags(text)) {
    const tag = /^<([a-z]+)/i.exec(match[0])[1].toLowerCase();
    for (const [key, url] of attributes(match[0])) {
      if ((tag === "a" && key === "href") || (tag === "img" && key === "src")) {
        result.push({ url, index: match.index, used: true });
      }
    }
  }
  return result;
}

const markdowns = new Map();
for (const file of files(root)) {
  if (/\.md$/i.test(file)) markdowns.set(file, markdown(file));
}
const ids = new Map();
const usedImages = new Set();
let checked = 0;

function checkLink(source, text, { url, index, used }) {
  const raw = url.replace(/\\([\p{Punctuation}])/gu, "$1");
  if (/^(?:[a-z][a-z\d+.-]*:|\/\/)/i.test(raw)) return;
  checked++;
  const report = message => problems.push(`${relative(source)}:${lineNumber(text, index)}: ${message} (${url})`);
  const hash = raw.indexOf("#");
  const target = (hash < 0 ? raw : raw.slice(0, hash)).split("?")[0];
  let name, anchor;
  try {
    name = decodeURIComponent(target);
    anchor = hash < 0 ? "" : decodeURIComponent(raw.slice(hash + 1));
  } catch {
    return report("invalid URL encoding");
  }
  let file = name ? path.resolve(name.startsWith("/") ? root : path.dirname(source), name.replace(/^\//, "")) : source;
  const inside = p => p === root || p.startsWith(root + path.sep);
  if (!inside(file)) return report("path leaves the repository");
  let info;
  try {
    if (!inside(realpathSync(file))) return report("link points outside the repository");
    info = statSync(file);
    if (anchor && info.isDirectory()) {
      file = path.join(file, "README.md");
      if (!inside(realpathSync(file))) return report("link points outside the repository");
      info = statSync(file);
    }
  } catch {
    return report("missing path");
  }
  if (file.startsWith(gallery + path.sep) && /\.png$/i.test(file) && used) usedImages.add(file);
  if (!anchor || !info.isFile()) return;
  if (/\.(md|html?)$/i.test(file)) {
    if (!ids.has(file)) ids.set(file, anchors(file, markdowns.get(file) ?? readFileSync(file, "utf8")));
    if (!ids.get(file).has(anchor)) report("unknown anchor");
  } else if (/^L\d+(?:-L\d+)?$/.test(anchor)) {
    const [first, last = first] = anchor.match(/\d+/g).map(Number);
    const lines = readFileSync(file, "utf8").replace(/\r?\n$/, "").split(/\r?\n/).length;
    if (first < 1 || last < first || last > lines) {
      report("line anchor outside file");
    }
  }
}

for (const [file, text] of markdowns) ids.set(file, anchors(file, text));
for (const [file, text] of markdowns) for (const link of links(text)) checkLink(file, text, link);
let images = 0;
let galleryFiles;
try {
  galleryFiles = [...files(gallery)];
} catch {
  problems.push("docs/images: missing or unreadable gallery directory");
}
for (const file of galleryFiles ?? []) {
  if (!/\.png$/i.test(file)) continue;
  images++;
  const data = readFileSync(file);
  if (data.length < 45 || data.subarray(0, 8).toString("hex") !== "89504e470d0a1a0a"
    || data.toString("ascii", 12, 16) !== "IHDR" || !data.readUInt32BE(16) || !data.readUInt32BE(20)
    || data.toString("ascii", data.length - 8, data.length - 4) !== "IEND") {
    problems.push(`${relative(file)}: empty or invalid gallery PNG`);
  }
  if (!usedImages.has(file)) problems.push(`${relative(file)}: unreferenced gallery PNG`);
}
if (galleryFiles && !images) problems.push("docs/images: no gallery PNGs");
if (problems.length) {
  for (const problem of problems) console.error(problem);
  process.exitCode = 1;
} else {
  console.log(`Documentation: ${markdowns.size} Markdown files, ${checked} local links, ${images} gallery PNGs`);
}
