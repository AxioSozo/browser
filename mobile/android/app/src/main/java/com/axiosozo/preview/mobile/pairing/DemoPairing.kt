package com.axiosozo.preview.mobile.pairing

/** Result of checking a code typed into the pairing dialog. */
enum class CodeCheck { Accepted, Empty, Rejected }

/**
 * Pure pairing rules for the local demo. AxioSozo Desktop is simulated: nothing
 * here talks to a network, account or other device.
 */
object DemoPairing {
    const val DEMO_CODE = "2468"
    const val MAX_LENGTH = 6

    /** Keeps only ASCII digits and caps the length, so the field never holds junk. */
    fun sanitize(raw: String): String = raw.filter { it in '0'..'9' }.take(MAX_LENGTH)

    fun check(code: String): CodeCheck {
        val trimmed = code.trim()
        return when {
            trimmed.isEmpty() -> CodeCheck.Empty
            trimmed == DEMO_CODE -> CodeCheck.Accepted
            else -> CodeCheck.Rejected
        }
    }
}
