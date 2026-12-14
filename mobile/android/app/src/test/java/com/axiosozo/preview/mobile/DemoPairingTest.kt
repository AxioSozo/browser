package com.axiosozo.preview.mobile

import com.axiosozo.preview.mobile.pairing.CodeCheck
import com.axiosozo.preview.mobile.pairing.DemoPairing
import org.junit.Assert.assertEquals
import org.junit.Test

class DemoPairingTest {
    @Test
    fun acceptsDemoCode() {
        assertEquals(CodeCheck.Accepted, DemoPairing.check("2468"))
        assertEquals(CodeCheck.Accepted, DemoPairing.check(" 2468 "))
    }

    @Test
    fun rejectsOtherCodes() {
        assertEquals(CodeCheck.Rejected, DemoPairing.check("1234"))
        assertEquals(CodeCheck.Rejected, DemoPairing.check("24680"))
        assertEquals(CodeCheck.Rejected, DemoPairing.check("246"))
    }

    @Test
    fun blankIsEmpty() {
        assertEquals(CodeCheck.Empty, DemoPairing.check(""))
        assertEquals(CodeCheck.Empty, DemoPairing.check("   "))
    }

    @Test
    fun sanitizeKeepsDigitsAndCapsLength() {
        assertEquals("2468", DemoPairing.sanitize("2a4-6 8"))
        assertEquals("123456", DemoPairing.sanitize("1234567890"))
        assertEquals("", DemoPairing.sanitize("abc٣"))
    }
}
