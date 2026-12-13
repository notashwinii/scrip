import { Component, type ErrorInfo, type ReactNode } from "react";

export interface ErrorBoundaryProps {
  readonly children: ReactNode;
  /** What Reload does; reloads the page by default. */
  readonly onReload?: () => void;
}

interface State {
  readonly error: Error | null;
}

/**
 * Catches a rendering failure anywhere below it and offers a reload, instead of leaving a
 * blank window. Typed text the scratchpad has not saved yet survives the reload.
 */
export class ErrorBoundary extends Component<ErrorBoundaryProps, State> {
  override state: State = { error: null };

  static getDerivedStateFromError(error: unknown): State {
    return { error: error instanceof Error ? error : new Error(String(error)) };
  }

  override componentDidCatch(error: unknown, info: ErrorInfo): void {
    console.error("the window failed to render", error, info.componentStack);
  }

  override render(): ReactNode {
    const { error } = this.state;
    if (error === null) {
      return this.props.children;
    }
    const reload = this.props.onReload ?? (() => window.location.reload());
    return (
      <main className="mx-auto max-w-[640px] px-4 pt-10">
        <section role="alert" className="card p-5">
          <h1 className="mb-2 text-[15px] font-semibold text-ink">
            This window ran into a problem
          </h1>
          <p className="mb-3 text-[13px] text-muted">
            Your clips are still saved. Reloading usually fixes this.
          </p>
          <p className="mb-4 rounded-lg bg-surface-subtle px-3 py-2 font-mono text-[12px] break-words text-ink">
            {error.message || "Unknown error"}
          </p>
          <button type="button" className="btn btn-primary" onClick={reload}>
            Reload
          </button>
        </section>
      </main>
    );
  }
}
