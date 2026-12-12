/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. https://mozilla.org/MPL/2.0/ */

import { Workspace } from "./Workspace.sys.mjs";

// Parent half of the page actor: console messages flow up, tool queries flow down.
export class AxioSozoWorkspacePageParent extends JSWindowActorParent {
  receiveMessage({ name, data }) {
    if (name !== "console") return;
    const browser = this.browsingContext?.top?.embedderElement;
    if (browser) Workspace.consoleMessage(browser, data);
  }
}
