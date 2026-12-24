import { notFound, redirect } from 'next/navigation';
import { pageMarkdown } from '@/lib/llm';
import { markdownUrl, pageInOtherVersion, source } from '@/lib/source';

export const revalidate = false;

export async function GET(_req: Request, { params }: { params: Promise<{ slug?: string[] }> }) {
  const { slug } = await params;
  const page = source.getPage(slug);
  if (!page) {
    const elsewhere = pageInOtherVersion(slug);
    if (elsewhere) redirect(markdownUrl(elsewhere));
    notFound();
  }

  return new Response(await pageMarkdown(page), {
    headers: { 'Content-Type': 'text/markdown; charset=utf-8' },
  });
}

export function generateStaticParams() {
  return source.generateParams();
}
