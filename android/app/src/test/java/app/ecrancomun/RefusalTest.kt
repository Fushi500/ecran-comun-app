package app.ecrancomun

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class RefusalTest {
    @Test
    fun aHostThatRefusesThisDeviceEndsOnTheFirstDisconnect() {
        // ec_core::client::NOT_TRUSTED, as the native disconnected event reports it.
        assertEquals(Refusal.Kind.HOST_DOES_NOT_TRUST_US, Refusal.classify("the host does not trust this device"))
    }

    @Test
    fun aChangedHostKeyEndsAtOnce() {
        val reason =
            "connection: the cryptographic handshake failed: error 49: invalid peer certificate: ApplicationVerificationFailure"
        assertEquals(Refusal.Kind.HOST_KEY_CHANGED, Refusal.classify(reason))
    }

    @Test
    fun otherReasonsKeepReconnecting() {
        for (reason in listOf("protocol: expected host Hello", "connection: timed out", "connection lost", "")) {
            assertNull(reason, Refusal.classify(reason))
        }
    }
}
