import { docs } from '@/.source/server';
import { type InferPageType, loader } from 'fumadocs-core/source';
import type { Folder } from 'fumadocs-core/page-tree';
import { type DocsVersion, docsVersion, docsVersions, defaultVersion } from '@/lib/versions';

export const source = loader({
  baseUrl: '/docs',
  source: docs.toFumadocsSource(),
});

export type DocsPageData = InferPageType<typeof source>;

export function markdownUrl(page: DocsPageData) {
  return `${page.url}.mdx`;
}

export function pageImage(page: DocsPageData) {
  const segments = [...page.slugs, 'image.png'];
  return { segments, url: `/og/docs/${segments.join('/')}` };
}

export function pageVersion(page: DocsPageData): DocsVersion {
  return docsVersion(page.slugs[0]) ?? defaultVersion;
}

/** The page at the same path in `version`, if it has one. */
export function counterpart(page: DocsPageData, version: DocsVersion) {
  return source.getPage([version.slug, ...page.slugs.slice(1)]);
}

/** For a versioned path whose version lacks the page, such as a 3.0-only page under v2. */
export function pageInOtherVersion(slugs: string[] | undefined) {
  const [version, ...rest] = slugs ?? [];
  if (!docsVersion(version)) return undefined;
  return docsVersions
    .filter((other) => other.slug !== version)
    .map((other) => source.getPage([other.slug, ...rest]))
    .find((page) => page !== undefined);
}

export function otherVersions(page: DocsPageData) {
  const current = pageVersion(page);
  return docsVersions.filter((version) => version !== current);
}

/** The sidebar root folder that holds `version`'s pages, its start page first. */
export function versionTree(version: DocsVersion): Folder | undefined {
  const start = `/docs/${version.slug}`;
  return source.pageTree.children.find(
    (node): node is Folder =>
      node.type === 'folder' &&
      node.children.some((child) => child.type === 'page' && child.url === start),
  );
}
