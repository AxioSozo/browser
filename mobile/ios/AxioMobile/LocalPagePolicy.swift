import Foundation

/// Which navigations the preview web view may perform: only the bundled page itself
/// (including in-page fragment jumps). Everything else, including other local files,
/// `about:`, `data:` and any network URL, is cancelled.
enum LocalPagePolicy {
    static func allows(_ url: URL?, onlyFile allowed: URL) -> Bool {
        guard let url, url.isFileURL, allowed.isFileURL else { return false }
        return canonicalPath(url) == canonicalPath(allowed)
    }

    private static func canonicalPath(_ url: URL) -> String {
        url.standardizedFileURL.resolvingSymlinksInPath().path
    }
}
