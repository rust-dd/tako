import type { MetadataRoute } from 'next';
import { siteUrl } from '@/lib/site';
import { pageVersion, source } from '@/lib/source';
import { defaultVersion } from '@/lib/versions';

export const revalidate = false;

export default function sitemap(): MetadataRoute.Sitemap {
  return [
    { url: siteUrl, changeFrequency: 'monthly', priority: 1 },
    ...source.getPages().map((page) => ({
      url: `${siteUrl}${page.url}`,
      lastModified: page.data.lastModified,
      changeFrequency: 'monthly' as const,
      priority: pageVersion(page) !== defaultVersion ? 0.3 : page.slugs.length === 1 ? 0.9 : 0.7,
    })),
  ];
}
