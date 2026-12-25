/** How a flow's jobs ended, counted. `videos` is the files saved, when it's a batch. */
export interface FlowEnd {
  done: number;
  failed: number;
  cancelled: number;
  /** Finished jobs that made a file. */
  results: number;
  videos: number;
}

/** The headline once everything a flow started has ended. */
export function flowHeading({ done, failed, cancelled, results, videos }: FlowEnd): string {
  if (failed > 0) {
    if (done > 0) return `${done} done, ${failed} couldn't be finished`;
    return failed > 1 ? `${failed} couldn't be finished` : "That didn't work";
  }
  if (cancelled > 0) return done > 0 ? `${done} done, ${cancelled} cancelled` : "Cancelled";
  if (videos > 1) return `All ${videos} done`;
  if (done > 1) return `All ${done} done`;
  return results > 0 ? "Done" : "Finished";
}
