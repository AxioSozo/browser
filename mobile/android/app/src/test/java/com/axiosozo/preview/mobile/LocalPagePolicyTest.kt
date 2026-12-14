package com.axiosozo.preview.mobile

import com.axiosozo.preview.mobile.web.LocalPagePolicy
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class LocalPagePolicyTest {
    @Test
    fun onlyInPageAnchorsNavigate() {
        assertTrue(LocalPagePolicy.allowsNavigation("about:blank#varens"))
        assertFalse(LocalPagePolicy.allowsNavigation("about:blank"))
        assertFalse(LocalPagePolicy.allowsNavigation("https://example.com/"))
        assertFalse(LocalPagePolicy.allowsNavigation("file:///android_asset/garden.html"))
        assertFalse(LocalPagePolicy.allowsNavigation("intent://scan/#Intent;end"))
    }

    @Test
    fun onlyInlineRequestsLoad() {
        assertTrue(LocalPagePolicy.allowsRequest("data:image/svg+xml,%3Csvg%2F%3E"))
        assertTrue(LocalPagePolicy.allowsRequest("about:blank"))
        assertFalse(LocalPagePolicy.allowsRequest("https://example.com/x.png"))
        assertFalse(LocalPagePolicy.allowsRequest("content://media/external"))
        assertFalse(LocalPagePolicy.allowsRequest("file:///sdcard/x"))
    }
}
