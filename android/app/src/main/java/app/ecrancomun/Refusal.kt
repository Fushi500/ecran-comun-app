package app.ecrancomun

/**
 * A disconnect that will not heal by reconnecting, so the viewer ends the session with a
 * clear error instead of an endless "Reconnecting". Reads the `reason` of the native
 * `disconnected` event (`ec_core::client`):
 *
 * - `the host does not trust this device` (`ec_core::client::NOT_TRUSTED`): the host
 *   refused this device's certificate (TLS alert access_denied), on the first attempt.
 * - `... invalid peer certificate ...`: the host's key is not the one this device knows.
 *
 * Neither is transient, so both end the session at once. Any other reason reconnects.
 */
object Refusal {
    enum class Kind { HOST_DOES_NOT_TRUST_US, HOST_KEY_CHANGED }

    /** `ec_core::client::NOT_TRUSTED`. */
    const val NOT_TRUSTED = "the host does not trust this device"

    fun classify(reason: String): Kind? = when {
        reason.contains(NOT_TRUSTED) -> Kind.HOST_DOES_NOT_TRUST_US
        reason.contains("invalid peer certificate") -> Kind.HOST_KEY_CHANGED
        else -> null
    }
}
