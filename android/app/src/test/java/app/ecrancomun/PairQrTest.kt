package app.ecrancomun

import java.net.SocketTimeoutException
import java.util.concurrent.TimeoutException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PairQrTest {
    @Test
    fun handshakeTimeoutAdvancesToTheActualNextAddressAndStopsAtTheEnd() {
        val addresses = listOf("192.168.1.20:47900", "100.64.0.7:47900", "[fd7a:115c:a1e0::1]:47900")
        val attempts = generateSequence(PairAttempt(addresses)) { it.nextAfter(SocketTimeoutException()) }
            .take(addresses.size + 1).toList()
        assertEquals(addresses, attempts.map { it.address })
        assertEquals(listOf(1, 2, 3), attempts.map { it.number })
        assertEquals(listOf(3, 3, 3), attempts.map { it.count })
        assertNull(PairAttempt(listOf(addresses.first())).nextAfter(SocketTimeoutException()))
    }

    @Test
    fun aPinRefusalOrLaterFailureNeverTriesAnotherAddress() {
        val attempt = PairAttempt(listOf("192.168.1.20:47900", "100.64.0.7:47900"))
        for (error in listOf(
            RuntimeException("pairing failed: wrong PIN"),
            RuntimeException("timed out: pairing step"),
            RuntimeException("Couldn’t reach ${attempt.address} over UDP."),
            RuntimeException("saving paired device failed"),
            RuntimeException(SocketTimeoutException()),
            TimeoutException(),
        )) {
            assertNull(error.toString(), attempt.nextAfter(error))
        }
    }

    @Test
    fun hostCodesAreRead() {
        assertEquals(
            PairQr(listOf("192.168.1.20:47900", "100.64.0.7:47900"), "012345"),
            PairQr.parse("ecrancomun://pair?addrs=192.168.1.20:47900,100.64.0.7:47900&pin=012345"),
        )
        assertEquals(
            PairQr(listOf("10.0.0.5:47900"), "999999"),
            PairQr.parse("  ecrancomun://pair?pin=999999&addrs=10.0.0.5:47900\n"),
        )
        assertEquals(
            PairQr(listOf("[fd7a:115c:a1e0::1]:47900", "[::ffff:192.0.2.1]:1", "[1:2:3:4:5:6:7:8]:65535"), "123456"),
            PairQr.parse("ecrancomun://pair?addrs=[fd7a:115c:a1e0::1]:47900,[::ffff:192.0.2.1]:1,[1:2:3:4:5:6:7:8]:65535&pin=123456"),
        )
    }

    @Test
    fun percentEscapesAreDecoded() {
        assertEquals(
            PairQr(listOf("192.168.1.20:47900", "[fd7a:115c:a1e0::1]:47900"), "123456"),
            PairQr.parse("ecrancomun://pair?addrs=192.168.1.20%3A47900%2C%5Bfd7a%3A115c%3Aa1e0%3A%3A1%5D%3a47900&pin=%3123456"),
        )
        assertEquals(PairQr(listOf("10.0.0.5:47900"), "123456"), PairQr.parse("ecrancomun://pair?%61ddrs=10.0.0.5:47900&pin=12345%36"))
    }

    @Test
    fun theSameAddressIsTriedOnce() {
        assertEquals(listOf("10.0.0.5:47900", "10.0.0.6:47900"),
            PairQr.parse("ecrancomun://pair?addrs=10.0.0.5:47900,10.0.0.6:47900,10.0.0.5:47900&pin=123456")?.addrs)
    }

    @Test
    fun eightAddressesAtMost() {
        val eight = (1..8).joinToString(",") { "10.0.0.$it:47900" }
        assertEquals(8, PairQr.parse("ecrancomun://pair?addrs=$eight&pin=123456")?.addrs?.size)
        assertNull(PairQr.parse("ecrancomun://pair?addrs=$eight,10.0.0.9:47900&pin=123456"))
    }

    @Test
    fun otherCodesAreRefused() {
        val bad = listOf(
            "",
            "hello",
            "https://example.net/?addrs=10.0.0.5:47900&pin=123456",
            "ecrancomun://other?addrs=10.0.0.5:47900&pin=123456",
            "ecrancomun://pair/?addrs=10.0.0.5:47900&pin=123456",
            "ecrancomun:pair?addrs=10.0.0.5:47900&pin=123456",
            "ecrancomun://pair",
            "ecrancomun://pair?",
            "ecrancomun://pair?pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900",
            "ecrancomun://pair?addrs=&pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900,&pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900,,10.0.0.6:47900&pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=12345",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=1234567",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=12345a",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=12345٣",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=+12345",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=123456&pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900&addrs=10.0.0.6:47900&pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=123456&fp=abc",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=123456&",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=123456#x",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=%3",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=%zz3456",
            "ecrancomun://pair?addrs=10.0.0.5%2047900&pin=123456",
            "ecrancomun://pair?addrs=10.0.0.5:47900&pin=12%C3%A9456",
        )
        for (text in bad) assertNull(text, PairQr.parse(text))
    }

    @Test
    fun onlyIpLiteralsWithAPort() {
        for (ok in listOf("0.0.0.0:1", "255.255.255.255:65535", "[::1]:47900", "[::]:47900", "[fe80::1:2]:47900", "[1::]:2")) {
            assertEquals(ok, true, PairQr.isSocketAddress(ok))
        }
        for (bad in listOf(
            "10.0.0.5", "10.0.0.5:", "10.0.0.5:0", "10.0.0.5:65536", "10.0.0.5:+1", "10.0.0.5:47900x",
            "256.0.0.1:47900", "10.0.0:47900", "10.0.0.5.6:47900", "010.0.0.5:47900", "10..0.5:47900",
            "host.local:47900", "localhost:47900", ":47900",
            "::1:47900", "[::1]", "[::1]47900", "[]:47900", "[:::1]:47900", "[1::2::3]:47900",
            "[1:2:3:4:5:6:7:8:9]:47900", "[1:2:3:4:5:6:7]:47900", "[12345::1]:47900", "[g::1]:47900",
            "[fe80::1%eth0]:47900", "[::ffff:300.0.0.1]:47900", "[1:2:3:4:5:6:7:1.2.3.4]:47900",
        )) {
            assertEquals(bad, false, PairQr.isSocketAddress(bad))
        }
    }
}
