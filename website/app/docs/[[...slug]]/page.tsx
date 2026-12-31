import {
  type DocsPageData,
  markdownUrl,
  pageImage,
  pageInOtherVersion,
  pageVersion,
  source,
} from '@/lib/source';
import { repoUrl, siteName, siteUrl } from '@/lib/site';
import { defaultVersion } from '@/lib/versions';
import {
  DocsPage,
  DocsBody,
  DocsDescription,
  DocsTitle,
} from 'fumadocs-ui/page';
import { MarkdownCopyButton, ViewOptionsPopover } from 'fumadocs-ui/layouts/docs/page';
import { notFound, redirect } from 'next/navigation';
import { getMDXComponents } from '@/mdx-components';
import { JsonLd } from '@/components/JsonLd';
import { RustExample, type RustExampleProps } from '@/components/RustExample';
import { VersionBanner } from '@/components/VersionBanner';
import type { Metadata } from 'next';

export default async function Page(props: {
  params: Promise<{ slug?: string[] }>;
}) {
  const params = await props.params;
  const page = source.getPage(params.slug);
  if (!page) {
    const elsewhere = pageInOtherVersion(params.slug);
    if (elsewhere) redirect(elsewhere.url);
    notFound();
  }

  const MDX = page.data.body;
  const markdown = markdownUrl(page);
  const version = pageVersion(page);

  return (
    <DocsPage toc={page.data.toc} full={page.data.full} lastUpdate={page.data.lastModified}>
      <JsonLd data={breadcrumbList(page)} />
      <DocsTitle>{page.data.title}</DocsTitle>
      <DocsDescription>{page.data.description}</DocsDescription>
      <VersionBanner page={page} />
      <div className="flex flex-row flex-wrap items-center gap-2 border-b pb-6">
        <MarkdownCopyButton markdownUrl={markdown} />
        <ViewOptionsPopover
          markdownUrl={markdown}
          githubUrl={`${repoUrl}/blob/main/website/content/docs/${page.path}`}
        />
      </div>
      <DocsBody>
        {/* The MDX H1 stays in the source for the Markdown export; DocsTitle is the page heading. */}
        <MDX
          components={getMDXComponents({
            h1: () => null,
            RustExample: (example: RustExampleProps) => <RustExample {...example} version={version} />,
          })}
        />
      </DocsBody>
    </DocsPage>
  );
}

function breadcrumbList(page: DocsPageData) {
  const version = pageVersion(page);
  const trail = [{ name: `${version.title} documentation`, url: `/docs/${version.slug}` }];
  for (let depth = 2; depth < page.slugs.length; depth++) {
    const parent = source.getPage(page.slugs.slice(0, depth));
    if (parent) trail.push({ name: parent.data.title, url: parent.url });
  }
  if (page.slugs.length > 1) trail.push({ name: page.data.title, url: page.url });

  return {
    '@context': 'https://schema.org',
    '@type': 'BreadcrumbList',
    itemListElement: trail.map((item, i) => ({
      '@type': 'ListItem',
      position: i + 1,
      name: item.name,
      item: `${siteUrl}${item.url}`,
    })),
  };
}

export async function generateStaticParams() {
  return source.generateParams();
}

export async function generateMetadata(props: {
  params: Promise<{ slug?: string[] }>;
}): Promise<Metadata> {
  const params = await props.params;
  const page = source.getPage(params.slug);
  if (!page) return {};

  const image = pageImage(page).url;
  const version = pageVersion(page);
  const title =
    version === defaultVersion ? page.data.title : `${page.data.title} (${version.title}, ${version.label})`;

  return {
    title,
    description: page.data.description,
    alternates: {
      canonical: page.url,
      types: { 'text/markdown': markdownUrl(page) },
    },
    openGraph: {
      type: 'article',
      siteName,
      locale: 'en_US',
      url: page.url,
      title,
      description: page.data.description,
      images: image,
    },
    twitter: {
      card: 'summary_large_image',
      images: image,
    },
  };
}
