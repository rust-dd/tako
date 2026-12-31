import type { BaseLayoutProps, LinkItemType } from 'fumadocs-ui/layouts/shared';
import { docsVersions, defaultDocsUrl } from '@/lib/versions';

const externalLinks: LinkItemType[] = [
  {
    text: 'crates.io',
    url: 'https://crates.io/crates/tako-rs',
    external: true,
  },
  {
    text: 'docs.rs',
    url: 'https://docs.rs/tako-rs',
    external: true,
  },
  {
    text: 'GitHub',
    url: 'https://github.com/rust-dd/tako',
    external: true,
  },
];

export const baseOptions: BaseLayoutProps = {
  nav: {
    title: (
      <>
        <span className="font-mono font-semibold">🐙 tako</span>
      </>
    ),
  },
  links: [
    {
      text: 'Documentation',
      url: defaultDocsUrl,
      active: 'nested-url',
    },
    ...externalLinks,
  ],
  githubUrl: 'https://github.com/rust-dd/tako',
};

/** The home page has no sidebar version switcher, so its header lists the versions. */
export const homeOptions: BaseLayoutProps = {
  ...baseOptions,
  links: [
    {
      type: 'menu',
      text: 'Documentation',
      items: docsVersions.map(({ slug, title, label }) => ({
        text: title,
        description: label,
        url: `/docs/${slug}`,
      })),
    },
    ...externalLinks,
  ],
};
