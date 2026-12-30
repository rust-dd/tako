export interface DocsVersion {
  slug: string;
  release: string;
  title: string;
  label: string;
  released: boolean;
  gitRef: string;
  /** Its `RustExample`s read frozen copies of the workspace files from `snapshots/<slug>/`. */
  snapshot?: boolean;
}

const v2: DocsVersion = {
  slug: 'v2',
  release: '2.8',
  title: 'Tako 2.8',
  label: 'previous release',
  released: true,
  gitRef: 'v2.8.1',
  snapshot: true,
};

const v3: DocsVersion = {
  slug: 'v3',
  release: '3.0',
  title: 'Tako 3.0',
  label: 'current release',
  released: true,
  gitRef: 'v3.0.0',
};

export const docsVersions = [v3, v2];

/** Where `/docs` and unversioned `/docs/*` URLs redirect. */
export const stableVersion = v3;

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
