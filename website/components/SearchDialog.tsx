'use client';

import { useDocsSearch } from 'fumadocs-core/search/client';
import {
  SearchDialog as Dialog,
  SearchDialogClose,
  SearchDialogContent,
  SearchDialogFooter,
  SearchDialogHeader,
  SearchDialogIcon,
  SearchDialogInput,
  SearchDialogList,
  SearchDialogOverlay,
  TagsList,
  TagsListItem,
} from 'fumadocs-ui/components/dialog/search';
import type { SharedProps } from 'fumadocs-ui/contexts/search';
import { usePathname } from 'next/navigation';
import { useState } from 'react';
import { type DocsVersion, docsVersion, docsVersions, defaultVersion } from '@/lib/versions';

/** Searches the docs version of the current page, or the stable one outside the docs. */
export default function SearchDialog(props: SharedProps) {
  const pathname = usePathname();
  const [, root, slug] = pathname.split('/');
  const version = (root === 'docs' && docsVersion(slug)) || defaultVersion;

  return <VersionedSearch {...props} key={version.slug} version={version} />;
}

// fumadocs-ui 16's default dialog puts the footer outside the content, so it shows on every page.
function VersionedSearch({ version, ...props }: SharedProps & { version: DocsVersion }) {
  const [tag, setTag] = useState<string | undefined>(version.slug);
  const { search, setSearch, query } = useDocsSearch({ type: 'fetch', tag });

  return (
    <Dialog search={search} onSearchChange={setSearch} isLoading={query.isLoading} {...props}>
      <SearchDialogOverlay />
      <SearchDialogContent>
        <SearchDialogHeader>
          <SearchDialogIcon />
          <SearchDialogInput />
          <SearchDialogClose />
        </SearchDialogHeader>
        <SearchDialogList items={query.data !== 'empty' ? query.data : null} />
        <SearchDialogFooter>
          <TagsList tag={tag} onTagChange={setTag}>
            {docsVersions.map(({ slug, title, label }) => (
              <TagsListItem key={slug} value={slug}>
                {title} ({label})
              </TagsListItem>
            ))}
          </TagsList>
        </SearchDialogFooter>
      </SearchDialogContent>
    </Dialog>
  );
}
