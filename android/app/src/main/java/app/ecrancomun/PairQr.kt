package app.ecrancomun

import java.net.SocketTimeoutException

/** An address from the scan or a single manually entered address. Never retain the PIN here. */
internal class PairAttempt(private val addresses: List<String>, private val index: Int = 0) {
    val address = addresses[index]
    val number = index + 1
    val count = addresses.size

    /** [Native.pair] signals this timeout only before the host could have used the PIN. */
    fun nextAfter(failure: Throwable): PairAttempt? =
        if (failure is SocketTimeoutException && number < count) PairAttempt(addresses, index + 1) else null
}

/**
 * The host's pairing QR code: `ecrancomun://pair?addrs=<ip1>:47900,<ip2>:47900&pin=<6 digits>`.
 * [addrs] are `a.b.c.d:port` or `[v6]:port`, in the host's order (LAN first, then Tailscale),
 * tried in order on connection timeout. Anything else is not ours and [parse] answers null.
 */
data class PairQr(val addrs: List<String>, val pin: String) {
    companion object {
        const val MAX_ADDRS = 8
        private const val PREFIX = "ecrancomun://pair?"
        private const val MAX_LENGTH = 1024

        fun parse(text: String): PairQr? {
            val value = text.trim()
            if (value.length > MAX_LENGTH || !value.startsWith(PREFIX, ignoreCase = true)) return null
            val query = value.substring(PREFIX.length)
            if ('#' in query) return null
            var addrs: List<String>? = null
            var pin: String? = null
            for (part in query.split('&')) {
                val eq = part.indexOf('=')
                if (eq <= 0) return null
                val key = decode(part.substring(0, eq)) ?: return null
                val raw = decode(part.substring(eq + 1)) ?: return null
                when (key) {
                    "addrs" -> {
                        if (addrs != null) return null
                        val list = raw.split(',')
                        if (list.size > MAX_ADDRS || list.any { !isSocketAddress(it) }) return null
                        addrs = list.distinct()
                    }
                    "pin" -> {
                        if (pin != null) return null
                        if (raw.length != 6 || !raw.all { it in '0'..'9' }) return null
                        pin = raw
                    }
                    else -> return null
                }
            }
            return PairQr(addrs ?: return null, pin ?: return null)
        }

        /** Percent-decoding; the payload is ASCII only, so a broken escape or any other byte refuses it. */
        private fun decode(value: String): String? {
            val out = StringBuilder(value.length)
            var i = 0
            while (i < value.length) {
                val c = value[i]
                if (c.code !in 0x21..0x7e) return null
                if (c == '%') {
                    if (i + 2 >= value.length) return null
                    val hi = hexDigit(value[i + 1])
                    val lo = hexDigit(value[i + 2])
                    val byte = hi * 16 + lo
                    if (hi < 0 || lo < 0 || byte !in 0x21..0x7e) return null
                    out.append(byte.toChar())
                    i += 3
                } else {
                    out.append(c)
                    i++
                }
            }
            return out.toString()
        }

        /** `a.b.c.d:port` or `[v6]:port`, IP literals only (never a name to look up). */
        fun isSocketAddress(value: String): Boolean {
            val colon = value.lastIndexOf(':')
            if (colon <= 0 || !isPort(value.substring(colon + 1))) return false
            val host = value.substring(0, colon)
            return if (host.startsWith('[') && host.endsWith(']')) {
                isIpv6(host.substring(1, host.length - 1))
            } else {
                isIpv4(host)
            }
        }

        private fun isPort(value: String): Boolean =
            value.length in 1..5 && value.all { it in '0'..'9' } && value.toInt() in 1..65535

        private fun isIpv4(value: String): Boolean {
            val parts = value.split('.')
            return parts.size == 4 && parts.all { part ->
                part.length in 1..3 && part.all { it in '0'..'9' } && part.toInt() <= 255 &&
                    (part.length == 1 || part[0] != '0')
            }
        }

        private fun isIpv6(value: String): Boolean {
            if (value.length !in 2..45) return false
            // An embedded IPv4 tail (`::ffff:192.0.2.1`) stands for the last two groups.
            val lastColon = value.lastIndexOf(':')
            val tail = value.substring(lastColon + 1)
            val head = if ('.' in tail) {
                if (lastColon < 0 || !isIpv4(tail)) return false
                value.substring(0, lastColon + 1) + "0:0"
            } else {
                value
            }
            val double = head.indexOf("::")
            if (double < 0) {
                val groups = head.split(':')
                return groups.size == 8 && groups.all(::isGroup)
            }
            if (head.indexOf("::", double + 1) >= 0) return false
            val left = head.substring(0, double).let { if (it.isEmpty()) emptyList() else it.split(':') }
            val right = head.substring(double + 2).let { if (it.isEmpty()) emptyList() else it.split(':') }
            // "::" stands for at least one group of zeros.
            return left.size + right.size <= 7 && (left + right).all(::isGroup)
        }

        private fun isGroup(value: String): Boolean = value.length in 1..4 && value.all { hexDigit(it) >= 0 }

        private fun hexDigit(c: Char): Int = if (c.code < 128) Character.digit(c, 16) else -1
    }
}
