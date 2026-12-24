'use client';

import DefaultSearchDialog from 'fumadocs-ui/components/dialog/search-default';
import type { SharedProps } from 'fumadocs-ui/contexts/search';
import { usePathname } from 'next/navigation';
import { docsVersion, docsVersions, stableVersion } from '@/lib/versions';

const tags = docsVersions.map((version) => ({
  name: `${version.title} (${version.label})`,
  value: version.slug,
}));

/** Searches the docs version of the current page, or the stable one outside the docs. */
export default function SearchDialog(props: SharedProps) {
  const pathname = usePathname();
  const [, root, slug] = pathname.split('/');
  const version = (root === 'docs' && docsVersion(slug)) || stableVersion;

  return <DefaultSearchDialog {...props} key={version.slug} defaultTag={version.slug} tags={tags} />;
}
