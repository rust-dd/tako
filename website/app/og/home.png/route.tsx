import { ImageResponse } from 'next/og';
import { OgImage, ogSize } from '@/components/OgImage';

export const revalidate = false;

export function GET() {
  return new ImageResponse(
    <OgImage
      title="Tako"
      description="HTTP/1.1, HTTP/2, HTTP/3, WebTransport, WebSocket, SSE and gRPC behind one router, on Tokio or Compio."
    />,
    ogSize,
  );
}
