package com.axiosozo.preview.mobile.web

/**
 * The preview WebView only ever shows the bundled garden.html, loaded with
 * loadDataWithBaseURL and a null base (document URL about:blank). Anything else
 * is refused: no navigation away, no subresources beyond inline data.
 */
object LocalPagePolicy {
    const val ASSET_NAME = "garden.html"
    private const val DOCUMENT_URL = "about:blank"

    /** Only in-page anchors on the loaded document may navigate. */
    fun allowsNavigation(url: String): Boolean = url.startsWith("$DOCUMENT_URL#")

    /** Inline data and the document itself; every other request is blocked. */
    fun allowsRequest(url: String): Boolean =
        url.startsWith("data:") || url == DOCUMENT_URL || allowsNavigation(url)
}
