package com.axiosozo.preview.mobile.pairing

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel

/**
 * In-memory pairing state. Survives rotation, never written to disk or saved
 * instance state, so it disappears with the process.
 */
class PairingViewModel : ViewModel() {
    var paired by mutableStateOf(false)
        private set

    fun submit(code: String): CodeCheck =
        DemoPairing.check(code).also { if (it == CodeCheck.Accepted) paired = true }

    fun unpair() {
        paired = false
    }
}
