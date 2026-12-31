import Link from 'next/link';
import { Callout } from 'fumadocs-ui/components/callout';
import { counterpart, type DocsPageData, otherVersions, pageVersion } from '@/lib/source';

export function VersionBanner({ page }: { page: DocsPageData }) {
  const version = pageVersion(page);

  return (
    <Callout
      type="info"
      title={`${version.title} docs, ${version.label}`}
      data-docs-version={version.slug}
    >
      This page documents tako-rs {version.release}.x.
      {otherVersions(page).map((other) => {
        const same = counterpart(page, other);
        return (
          <span key={other.slug}>
            {' '}
            <Link href={same?.url ?? `/docs/${other.slug}`} className="font-medium underline">
              {same ? `This page for ${other.title}` : `${other.title} docs`}
            </Link>{' '}
            ({other.label}).
          </span>
        );
      })}
    </Callout>
  );
}
