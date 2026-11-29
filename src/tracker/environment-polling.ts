import type { TrackerEnvironment } from './types.js';

/** Keep process checks sequential, including when a native check takes several seconds. */
export function pollTrackerEnvironment(read: () => Promise<TrackerEnvironment>, receive: (status: TrackerEnvironment) => void) {
  let active = true;
  let revision = 0;
  const refresh = async () => {
    const requestedRevision = revision;
    try {
      const status = await read();
      if (active && requestedRevision === revision) receive(status);
    } catch { /* Keep the last observation and retry the next poll. */ }
    finally {
      if (active) timer = setTimeout(refresh, 3000);
    }
  };
  // A Strict Mode effect can clean up before its first native call starts.
  let timer = setTimeout(refresh, 0);
  return {
    invalidate() { revision++; },
    stop() { active = false; clearTimeout(timer); },
  };
}
