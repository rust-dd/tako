import { notFound } from 'next/navigation';
import { llmsFull } from '@/lib/llm';
import { docsVersion, docsVersions } from '@/lib/versions';

export const revalidate = false;
export const dynamicParams = false;

export async function GET(_req: Request, { params }: { params: Promise<{ version: string }> }) {
  const version = docsVersion((await params).version);
  if (!version) notFound();

  return new Response(await llmsFull(version), {
    headers: { 'Content-Type': 'text/plain; charset=utf-8' },
  });
}

export function generateStaticParams() {
  return docsVersions.map((version) => ({ version: version.slug }));
}
