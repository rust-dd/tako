import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { ServerCodeBlock } from 'fumadocs-ui/components/codeblock.rsc';
import type { DocsVersion } from '@/lib/versions';
import { exampleRoot } from '@/lib/workspace';

export interface RustExampleProps {
  /**
   * Path to the example file, relative to the workspace root
   * (one directory above this `website/` folder).
   * Example: `examples/auth/src/main.rs` or `tako-rs-core/tests/routing.rs`.
   */
  path: string;
  /** The docs version whose copy of the file to show; the live workspace by default. */
  version?: DocsVersion;
}

export function RustExample({ path, version }: RustExampleProps) {
  const filePath = join(exampleRoot(version), path);

  let source: string;
  try {
    source = readFileSync(filePath, 'utf8');
  } catch {
    return (
      <pre className="rounded-md border border-red-500/40 bg-red-500/5 p-4 text-sm text-red-600">
        {`<RustExample path="${path}" /> — file not found at ${filePath}`}
      </pre>
    );
  }

  return (
    <ServerCodeBlock
      code={source.trimEnd()}
      lang="rust"
      themes={{ light: 'github-light', dark: 'github-dark' }}
      codeblock={{ title: path }}
    />
  );
}
