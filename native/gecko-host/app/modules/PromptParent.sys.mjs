/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

import { GeckoHost } from "resource://gecko-host/GeckoHost.sys.mjs";

/**
 * Gecko's prompt service (toolkit Prompter.sys.mjs) asks the window actor named "Prompt"
 * to show a page's alert(), confirm() or prompt(). Firefox registers its own front-end
 * for that name; this one forwards the question to the embedder over the pipe.
 *
 * The actor exists per window global, in every frame: `this.manager` (the parent's
 * WindowGlobalParent) says which document is asking, whatever the message claims.
 */
export class PromptParent extends JSWindowActorParent {
  receiveMessage({ name, data }) {
    if (name != "Prompt:Open") {
      return undefined;
    }
    return GeckoHost.openDialog(this, data);
  }

  didDestroy() {
    GeckoHost.closeDialogs(prompt => prompt.actor == this, "document_gone");
  }
}
