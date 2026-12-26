import { createRoot } from "react-dom/client";
import { RemoteBridge } from "./RemoteBridge";

// A React root of its own: the app itself renders only after its first commands have been
// answered, and those wait for the server.
const container = document.createElement("div");
document.body.append(container);
createRoot(container).render(<RemoteBridge />);
