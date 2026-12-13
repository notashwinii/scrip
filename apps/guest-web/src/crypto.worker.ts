/** The page's crypto worker: seals, opens and grinds proof of work off the UI thread. */

import { type WorkerRequest, handleWorkerRequest, responseTransfers } from "./crypto.js";

/** The part of a dedicated worker's global scope used here (the DOM lib types `self` as a window). */
interface WorkerScope {
  addEventListener(type: "message", listener: (event: MessageEvent<WorkerRequest>) => void): void;
  postMessage(message: unknown, transfer: Transferable[]): void;
}

const scope = self as unknown as WorkerScope;

scope.addEventListener("message", (event) => {
  const response = handleWorkerRequest(event.data);
  // Large results go back by transfer, not by copy.
  scope.postMessage(response, responseTransfers(response));
});
