import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import type { Node } from 'fumadocs-core/page-tree';
import { repoUrl, siteDescription, siteUrl } from '@/lib/site';
import { type DocsPageData, markdownUrl, pageVersion, source, versionTree } from '@/lib/source';
import { type DocsVersion, docsVersions, stableVersion } from '@/lib/versions';
import { exampleRoot } from '@/lib/workspace';

const rustExample = /<RustExample\s+path="([^"]+)"\s*\/>/g;

const keyFacts: Record<string, string[]> = {
  v2: [
    '- Install with `cargo add tako-rs` (`tako-rs = "2.8"`). Tako requires Rust 1.95 or newer and edition 2024.',
    '- Default features give Tokio with HTTP/1.1, raw TCP, Unix sockets, static files, and the core extractors and middleware. HTTP/2, HTTP/3, TLS, WebSocket (`ws`), SSE (`sse`), UDP, gRPC, and the bundled plugins are opt-in Cargo features.',
    '- Start servers with `Server::builder().build().try_spawn_http(listener, router)?`. The former `serve_*` free functions have been removed. With the `compio` feature, use `CompioServer` and Compio listeners. HTTP/1–3 and HTTP/3 WebTransport sessions support both runtimes; the raw QUIC API is Tokio-only.',
  ],
  v3: [
    '- Tako 3.0 is unreleased. Depend on the `main` branch: `tako-rs = { git = "https://github.com/rust-dd/tako", branch = "main" }`. Tako requires Rust 1.95 or newer and edition 2024.',
    '- Default features give Tokio with HTTP/1.1, raw TCP, Unix sockets, static files, and the core extractors and middleware. HTTP/2, HTTP/3, TLS, WebSocket (`ws`), SSE (`sse`), UDP, gRPC, and the bundled plugins are opt-in Cargo features.',
    '- Start every server from a plain `fn main` with one builder: `Server::builder().thread_per_core(Backend::Tokio).listen(Http, "0.0.0.0:8080").serve(router)?`. Listener protocols (`Http`, `Http1`, `H2c`, `Tls`, `H3`, `Proxy`, `Tcp`, `Udp`, `RawUnix`, `Quic`) live in `tako::server`. Inside `#[tokio::main]`, use `.multi_threaded(Backend::Tokio).on_current_runtime()` and `.serve(router).await`.',
    '- The `compio` feature adds Compio next to Tokio: use `Backend::Compio` with `thread_per_core`. The 2.x `serve_*`/`spawn_*` methods, `CompioServer`, and the `per-thread` features are gone.',
    '- Use `tako::time::{sleep, timeout}` in handlers, middleware, and plugins; they run on either runtime.',
  ],
};

export function llmsHeader(version: DocsVersion) {
  return [
    '# Tako',
    '',
    `> ${siteDescription}`,
    '',
    `These docs cover ${version.title} (${version.label}).`,
    '',
    'Key facts for writing Tako code:',
    '',
    '- The crates.io package is `tako-rs`; the library is imported as `tako` (`use tako::...`). The crate named `tako` on crates.io is an unrelated project, so never depend on it.',
    ...keyFacts[version.slug],
    '- Tako has no outbound HTTP client; use `reqwest` or `ureq`.',
    '- Every docs page is available as Markdown by appending `.mdx` to its URL.',
  ].join('\n');
}

/** The URL of a version's `llms.txt` or `llms-full.txt`; the stable version also owns the root ones. */
export function llmsUrl(version: DocsVersion, file: 'llms.txt' | 'llms-full.txt') {
  return version === stableVersion ? `${siteUrl}/${file}` : `${siteUrl}/${version.slug}/${file}`;
}

export function llmsIndex(version: DocsVersion) {
  const lines = [llmsHeader(version), '', '## Overview', ''];
  indexNodes(versionTree(version)?.children ?? [], 0, lines);
  lines.push(
    '',
    '## Optional',
    '',
    `- [Full documentation](${llmsUrl(version, 'llms-full.txt')}): every page above in one Markdown file`,
    version.released
      ? '- [API reference](https://docs.rs/tako-rs/latest/tako/): rustdoc for the `tako` crate'
      : `- API reference: run \`cargo doc --open\` on the \`${version.gitRef}\` branch; docs.rs has the released crate only`,
    `- [Examples](${repoUrl}/tree/${version.gitRef}/examples): runnable example crates for every transport`,
    `- [Releases](${repoUrl}/releases): changelog and migration notes`,
    ...docsVersions
      .filter((other) => other !== version)
      .map((other) => `- [${other.title} docs, ${other.label}](${llmsUrl(other, 'llms.txt')})`),
  );
  return lines.join('\n');
}

export async function llmsFull(version: DocsVersion) {
  const pages = await Promise.all(orderedPages(version).map(pageMarkdown));
  return [llmsHeader(version), ...pages].join('\n\n---\n\n');
}

export async function pageMarkdown(page: DocsPageData) {
  const version = pageVersion(page);
  const processed = await page.data.getText('processed');
  const body = await inlineRustExamples(processed.replace(/^\s*#\s+.*\n+/, ''), version);
  return [
    `# ${page.data.title}`,
    `> ${page.data.description}`,
    `Version: ${version.title} (${version.label}).`,
    body.trim(),
    `Source: ${siteUrl}${page.url}`,
  ].join('\n\n');
}

function indexNodes(nodes: Node[], depth: number, lines: string[]) {
  const indent = '  '.repeat(depth);
  let section = '';
  for (const node of nodes) {
    if (node.type === 'separator') {
      section = nodeName(node.name);
      lines.push('', `## ${section}`, '');
    } else if (node.type === 'page') {
      const page = source.getNodePage(node);
      if (page) lines.push(`${indent}${indexLine(page)}`);
    } else {
      // A folder named like its section heading would only repeat that heading.
      const flatten = depth === 0 && nodeName(node.name) === section;
      if (!flatten) lines.push(`${indent}- ${nodeName(node.name)}`);
      const childDepth = flatten ? depth : depth + 1;
      const index = node.index && source.getNodePage(node.index);
      if (index) lines.push(`${'  '.repeat(childDepth)}${indexLine(index)}`);
      indexNodes(node.children, childDepth, lines);
    }
  }
}

function indexLine(page: DocsPageData) {
  return `- [${page.data.title}](${siteUrl}${markdownUrl(page)}): ${page.data.description}`;
}

function orderedPages(version: DocsVersion) {
  const pages: DocsPageData[] = [];
  const visit = (nodes: Node[]) => {
    for (const node of nodes) {
      if (node.type === 'page') {
        const page = source.getNodePage(node);
        if (page) pages.push(page);
      } else if (node.type === 'folder') {
        const index = node.index && source.getNodePage(node.index);
        if (index) pages.push(index);
        visit(node.children);
      }
    }
  };
  visit(versionTree(version)?.children ?? []);
  return pages;
}

function nodeName(name: unknown) {
  return typeof name === 'string' ? name : '';
}

async function inlineRustExamples(markdown: string, version: DocsVersion) {
  const root = exampleRoot(version);
  const paths = [...new Set([...markdown.matchAll(rustExample)].map((match) => match[1]))];
  const files = new Map(
    await Promise.all(
      paths.map(async (path) => [path, await readFile(join(root, path), 'utf8')] as const),
    ),
  );
  return markdown.replace(
    rustExample,
    (_, path: string) =>
      `Source: [${path}](${repoUrl}/blob/${version.gitRef}/${path})\n\n\`\`\`rust\n${files.get(path)?.trimEnd()}\n\`\`\``,
  );
}
