import { execFileSync } from 'node:child_process';
import { defineConfig, defineDocs, frontmatterSchema } from 'fumadocs-mdx/config';
import lastModified from 'fumadocs-mdx/plugins/last-modified';
import { pageFields } from './lib/frontmatter';

export const docs = defineDocs({
  dir: 'content/docs',
  docs: {
    schema: frontmatterSchema.extend(pageFields),
    postprocess: {
      includeProcessedMarkdown: { headingIds: false },
    },
  },
});

// A shallow clone (the Vercel default) dates every file to the clone
// boundary, so pages only show a last-updated date from full history.
function isShallowClone() {
  try {
    return (
      execFileSync('git', ['rev-parse', '--is-shallow-repository'], { encoding: 'utf8' }).trim() ===
      'true'
    );
  } catch {
    return true;
  }
}

export default defineConfig({
  plugins: [lastModified(isShallowClone() ? { versionControl: async () => null } : {})],
});
