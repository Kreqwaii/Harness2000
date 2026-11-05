// SSE streaming for POST /api/agents/:id/send.
// EventSource cannot POST, so we parse the stream manually.

export type StreamCallback = (event: string, data: string) => void;

const SSE_BUFFER_FLUSH_MS = 0;

export async function streamAgentMessage(
  agentId: string,
  content: string,
  onEvent: StreamCallback,
  signal?: AbortSignal,
): Promise<void> {
  const response = await fetch(`/api/agents/${agentId}/send`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ content }),
    signal,
  });

  if (!response.ok || !response.body) {
    throw new Error(`Stream failed: ${response.status}`);
  }

  await readSseStream(response.body, onEvent);
}

async function readSseStream(body: ReadableStream<Uint8Array>, onEvent: StreamCallback): Promise<void> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';

  const flush = () => {
    // SSE frames are separated by blank lines.
    const frames = buffer.split('\n\n');
    buffer = frames.pop() ?? '';
    for (const frame of frames) {
      dispatchFrame(frame, onEvent);
    }
  };

  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    setTimeout(flush, SSE_BUFFER_FLUSH_MS);
  }

  buffer += decoder.decode();
  flush();
}

function dispatchFrame(frame: string, onEvent: StreamCallback): void {
  let event = 'message';
  const dataLines: string[] = [];

  for (const line of frame.split('\n')) {
    if (line.startsWith('event:')) {
      event = line.slice('event:'.length).trim();
    } else if (line.startsWith('data:')) {
      dataLines.push(line.slice('data:'.length).trimStart());
    }
  }

  if (dataLines.length > 0) {
    onEvent(event, dataLines.join('\n'));
  }
}
