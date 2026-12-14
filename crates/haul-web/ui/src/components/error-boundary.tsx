import { RotateCw, TriangleAlert } from 'lucide-react';
import { Component, type ErrorInfo, type ReactNode } from 'react';
import { Button } from '@/components/ui/button';

type State = { error: Error | null };

export class ErrorBoundary extends Component<{ children: ReactNode }, State> {
  override state: State = { error: null };

  static getDerivedStateFromError(error: Error): State {
    return { error };
  }

  override componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('UI render error:', error, info.componentStack);
  }

  override render() {
    if (!this.state.error) return this.props.children;
    return (
      <div className="grid h-dvh place-items-center bg-background p-6 text-foreground">
        <div className="flex max-w-md flex-col items-center gap-3 rounded-xl border bg-card p-6 text-center shadow-sm">
          <TriangleAlert aria-hidden className="size-8 text-destructive" />
          <h1 className="text-base font-semibold">Something went wrong</h1>
          <p className="text-sm text-muted-foreground">
            {this.state.error.message || 'The interface hit an unexpected error.'}
          </p>
          <Button variant="outline" onClick={() => location.reload()}>
            <RotateCw />
            Reload
          </Button>
        </div>
      </div>
    );
  }
}
