import type { ReactNode } from 'react';

export interface PageContainerProps {
  children: ReactNode;
  className?: string;
}

/** Standard outer gutter for ordinary Operator Console pages. */
export function PageContainer({ children, className = '' }: PageContainerProps) {
  return <div className={['p-6', className].filter(Boolean).join(' ')}>{children}</div>;
}
