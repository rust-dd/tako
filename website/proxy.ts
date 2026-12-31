import { isMarkdownPreferred, rewritePath } from 'fumadocs-core/negotiation';
import { type NextRequest, NextResponse } from 'next/server';
import { versionedDocsPath } from '@/lib/versions';

const docsMarkdown = rewritePath('/docs{/*path}', '/llms.mdx/docs{/*path}');

export default function proxy(request: NextRequest) {
  // A temporary redirect: these URLs move on with the stable release.
  const versioned = versionedDocsPath(request.nextUrl.pathname);
  if (versioned) {
    const url = request.nextUrl.clone();
    url.pathname = versioned;
    return NextResponse.redirect(url, 307);
  }
  if (isMarkdownPreferred(request)) {
    const target = docsMarkdown.rewrite(request.nextUrl.pathname);
    if (target) return NextResponse.rewrite(new URL(target, request.nextUrl));
  }
  return NextResponse.next();
}

export const config = {
  matcher: ['/docs', '/docs.mdx', '/docs/:path*'],
};
