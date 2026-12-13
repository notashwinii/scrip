/** The page's crypto worker: seals, opens and grinds proof of work off the UI thread. */

import { type WorkerRequest, handleWorkerRequest } from "./crypto.js";

/** The part of a dedicated worker's global scope used here (the DOM lib types `self` as a window). */
interface WorkerScope {
  addEventListener(type: "message", listener: (event: MessageEvent<WorkerRequest>) => void): void;
  postMessage(message: unknown): void;
}

const scope = self as unknown as WorkerScope;

scope.addEventListener("message", (event) => {
  scope.postMessage(handleWorkerRequest(event.data));
});
