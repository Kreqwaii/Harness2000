// Markdown + LaTeX rendering for chat messages.
// Assistant text is GFM markdown with $...$ / $$...$$ math (KaTeX).

import { memo } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import remarkMath from 'remark-math';
import rehypeKatex from 'rehype-katex';
import 'katex/dist/katex.min.css';

export const ChatMarkdown = memo(function ChatMarkdown({ text }: { text: string }) {
  return (
    <div className="chat-md">
      <ReactMarkdown
        remarkPlugins={[remarkGfm, remarkMath]}
        rehypePlugins={[[rehypeKatex, { errorColor: 'var(--error)', throwOnError: false, strict: false }]]}
        components={{
          code({ className, children, ...props }) {
            const isBlock = /language-/.test(className ?? '') || String(children).includes('\n');
            if (!isBlock) {
              return <code className="chat-code-inline" {...props}>{children}</code>;
            }
            return <code className={`chat-code-block ${className ?? ''}`} {...props}>{children}</code>;
          },
          pre({ children }) {
            return <pre className="chat-pre">{children}</pre>;
          },
          a({ children, href }) {
            return <a href={href} target="_blank" rel="noreferrer">{children}</a>;
          },
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
});
