export interface DocsVersion {
  slug: string;
  release: string;
  title: string;
  label: string;
  released: boolean;
  gitRef: string;
  /** Frozen copies of the workspace files its `RustExample`s show, relative to `website/`. */
  snapshot?: string;
}

const v2: DocsVersion = {
  slug: 'v2',
  release: '2.8',
  title: 'Tako 2.8',
  label: 'current release',
  released: true,
  gitRef: 'v2.8.1',
  snapshot: 'snapshots/v2',
};

const v3: DocsVersion = {
  slug: 'v3',
  release: '3.0',
  title: 'Tako 3.0',
  label: 'unreleased',
  released: false,
  gitRef: 'v3',
};

export const docsVersions = [v2, v3];

/** Where `/docs` and unversioned `/docs/*` URLs redirect. */
export const stableVersion = v2;

export const stableDocsUrl = `/docs/${stableVersion.slug}`;

export function docsVersion(slug: string | undefined): DocsVersion | undefined {
  return docsVersions.find((version) => version.slug === slug);
}

/** The `/docs/<version>/...` path an unversioned docs path moved to, or null. */
export function versionedDocsPath(pathname: string): string | null {
  const match = /^\/docs(\.mdx|\/.*)?$/.exec(pathname);
  if (!match) return null;
  const rest = match[1] ?? '';
  const first = rest.replace(/^[./]/, '').split('/')[0].replace(/\.mdx$/, '');
  if (docsVersion(first)) return null;
  return `${stableDocsUrl}${rest}`;
}
