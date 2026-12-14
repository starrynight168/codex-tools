export function createQueuedRefresh() {
  let running: Promise<void> | null = null;
  let queued: (() => Promise<void>) | null = null;

  return (task: () => Promise<void>, queueAfterCurrent = false): Promise<void> => {
    if (running) {
      if (queueAfterCurrent) queued = task;
      return running;
    }
    running = Promise.resolve().then(async () => {
      let next: (() => Promise<void>) | null = task;
      let failed = false;
      let lastError: unknown;
      try {
        while (next) {
          try {
            await next();
            failed = false;
          } catch (error) {
            failed = true;
            lastError = error;
          }
          next = queued;
          queued = null;
        }
        if (failed) throw lastError;
      } finally {
        running = null;
        queued = null;
      }
    });
    return running;
  };
}
