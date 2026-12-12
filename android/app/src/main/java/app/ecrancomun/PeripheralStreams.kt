package app.ecrancomun

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.AudioEffect
import android.media.audiofx.NoiseSuppressor
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Surface
import java.util.concurrent.Executor
import kotlin.math.abs

private const val TAG = "EcranComun"

/**
 * Records the microphone (voice communication source, 48 kHz, 10 ms reads) and sends it
 * as interleaved stereo. It keeps reading while [canSend] is false, so the level meter
 * works before the host is connected.
 */
class MicThread(
    private val context: Context,
    private val handle: Long,
    private val canSend: () -> Boolean,
    private val onLevel: (Double) -> Unit,
    private val onError: (String) -> Unit,
) : Thread("ec-mic") {
    @Volatile
    private var running = true

    fun quit() {
        running = false
    }

    override fun run() {
        if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            onError("no microphone permission")
            return
        }
        // Voice communication is mono on most devices; take stereo if that is all there is.
        val (record, channels) = open(AudioFormat.CHANNEL_IN_MONO)?.let { it to 1 }
            ?: open(AudioFormat.CHANNEL_IN_STEREO)?.let { it to 2 }
            ?: run {
                onError("the microphone could not be opened")
                return
            }
        val effects = mutableListOf<AudioEffect>()
        if (AcousticEchoCanceler.isAvailable()) {
            AcousticEchoCanceler.create(record.audioSessionId)?.let { it.enabled = true; effects += it }
        }
        if (NoiseSuppressor.isAvailable()) {
            NoiseSuppressor.create(record.audioSessionId)?.let { it.enabled = true; effects += it }
        }
        Log.i(TAG, "mic: $channels channel(s), effects ${effects.map { it.javaClass.simpleName }}")
        val input = ShortArray(FRAMES * channels)
        val stereo = ShortArray(FRAMES * 2)
        var peak = Pcm.FLOOR_DBFS
        var packets = 0
        try {
            record.startRecording()
            while (running) {
                val n = record.read(input, 0, input.size, AudioRecord.READ_BLOCKING)
                if (n == AudioRecord.ERROR_DEAD_OBJECT) {
                    onError("the microphone went away")
                    break
                }
                if (n <= 0) continue
                val samples = Pcm.toStereo(input, n / channels, channels, stereo)
                peak = maxOf(peak, Pcm.peakDbfs(stereo, samples))
                if (++packets % 10 == 0) {
                    onLevel(peak)
                    peak = Pcm.FLOOR_DBFS
                }
                if (canSend()) Native.sendMicPcm(handle, stereo, samples)
            }
        } finally {
            runCatching { record.stop() }
            effects.forEach { it.release() }
            record.release()
        }
    }

    private fun open(channelMask: Int): AudioRecord? {
        if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) return null
        val min = AudioRecord.getMinBufferSize(SAMPLE_RATE, channelMask, AudioFormat.ENCODING_PCM_16BIT)
        if (min <= 0) return null
        return try {
            val record = AudioRecord.Builder()
                .setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(channelMask)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .build(),
                )
                .setBufferSizeInBytes(maxOf(min, FRAMES * 2 * 2 * 4))
                .build()
            if (record.state == AudioRecord.STATE_INITIALIZED) record else null.also { record.release() }
        } catch (e: Exception) {
            Log.w(TAG, "mic open failed for mask $channelMask", e)
            null
        }
    }

    companion object {
        const val SAMPLE_RATE = 48_000
        /** 10 ms. */
        const val FRAMES = 480
    }
}

/**
 * Camera2 into an H.264 encoder (sent to the host) and a preview surface, through one
 * capture session. Frames go out in the sensor's orientation, which is landscape.
 */
class CameraStreamer(
    private val context: Context,
    private val handle: Long,
    private val front: Boolean,
    private val preview: SurfaceTexture,
    private val canSend: () -> Boolean,
    private val listener: Listener,
) {
    interface Listener {
        /** The capture size, once chosen (on the caller's thread). */
        fun onSize(size: Size, sensorOrientation: Int)

        /** Every second: frames sent per second, kbps, total frames not sent. */
        fun onStats(fps: Double, kbps: Double, dropped: Long)

        fun onError(message: String)
    }

    private val thread = HandlerThread("ec-camera").apply { start() }
    private val handler = Handler(thread.looper)
    private val executor = Executor { handler.post(it) }
    private var camera: CameraDevice? = null
    private var session: CameraCaptureSession? = null
    private var encoder: MediaCodec? = null
    private var encoderSurface: Surface? = null
    private var previewSurface: Surface? = null
    private var output: Thread? = null

    @Volatile
    private var running = false

    /** Choose the camera and size, start the encoder and open the camera. */
    fun start() {
        if (context.checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            listener.onError("no camera permission")
            return
        }
        val manager = context.getSystemService(CameraManager::class.java) ?: return listener.onError("no camera service")
        val wanted = if (front) CameraCharacteristics.LENS_FACING_FRONT else CameraCharacteristics.LENS_FACING_BACK
        val ids = manager.cameraIdList
        val id = ids.firstOrNull { manager.getCameraCharacteristics(it).get(CameraCharacteristics.LENS_FACING) == wanted }
            ?: ids.firstOrNull()
            ?: return listener.onError("this device has no camera")
        val chars = manager.getCameraCharacteristics(id)
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?: return listener.onError("the camera reports no sizes")
        val size = chooseSize(map.getOutputSizes(MediaCodec::class.java).orEmpty().toList(), 1280, 720)
            ?: return listener.onError("the camera has no size for the encoder")
        val range = chooseFps(chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES).orEmpty().toList(), 30)
        val fps = range?.upper ?: 30
        listener.onSize(size, chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0)

        val codec = createEncoder(size, fps) ?: return listener.onError("no usable H.264 encoder")
        encoder = codec
        encoderSurface = codec.createInputSurface()
        codec.start()
        preview.setDefaultBufferSize(size.width, size.height)
        previewSurface = Surface(preview)
        running = true
        Native.cameraStart(handle, size.width, size.height, fps, 0)
        output = Thread({ drain(codec) }, "ec-camera-out").also { it.start() }
        Log.i(TAG, "camera $id (front=$front) ${size.width}x${size.height} @ $range")

        try {
            manager.openCamera(id, executor, object : CameraDevice.StateCallback() {
                override fun onOpened(device: CameraDevice) {
                    if (!running) {
                        device.close()
                        return
                    }
                    camera = device
                    startSession(device, range)
                }

                override fun onDisconnected(device: CameraDevice) {
                    device.close()
                    listener.onError("the camera was taken by another app")
                }

                override fun onError(device: CameraDevice, error: Int) {
                    device.close()
                    listener.onError("camera error $error")
                }
            })
        } catch (e: Exception) {
            listener.onError(e.readable())
        }
    }

    private fun startSession(device: CameraDevice, range: Range<Int>?) {
        val targets = listOfNotNull(encoderSurface, previewSurface)
        val config = SessionConfiguration(
            SessionConfiguration.SESSION_REGULAR,
            targets.map { OutputConfiguration(it) },
            executor,
            object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(s: CameraCaptureSession) {
                    if (!running) return s.close()
                    session = s
                    try {
                        val request = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                            targets.forEach { addTarget(it) }
                            if (range != null) set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, range)
                        }.build()
                        s.setRepeatingRequest(request, null, handler)
                    } catch (e: Exception) {
                        listener.onError(e.readable())
                    }
                }

                override fun onConfigureFailed(s: CameraCaptureSession) {
                    listener.onError("the camera session could not be configured")
                }
            },
        )
        try {
            device.createCaptureSession(config)
        } catch (e: Exception) {
            listener.onError(e.readable())
        }
    }

    /** Encoder output to the host; codec config is held and put before keyframes. */
    private fun drain(codec: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        val framer = CameraFramer()
        var sent = 0
        var bytes = 0L
        var dropped = 0L
        var windowStart = SystemClock.uptimeMillis()
        while (running) {
            val index = try {
                codec.dequeueOutputBuffer(info, 10_000)
            } catch (e: IllegalStateException) {
                break
            }
            if (index >= 0) {
                val buf = codec.getOutputBuffer(index)
                if (buf != null && info.size > 0) {
                    val out = framer.process(
                        buf,
                        info.offset,
                        info.size,
                        isConfig = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0,
                        keyframe = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0,
                    )
                    if (out != null) {
                        if (canSend()) {
                            Native.sendCamera(handle, out.buf, out.offset, out.size, out.keyframe, info.presentationTimeUs)
                            sent++
                            bytes += out.size
                        } else {
                            dropped++
                        }
                    }
                }
                codec.releaseOutputBuffer(index, false)
            }
            val now = SystemClock.uptimeMillis()
            if (now - windowStart >= 1_000) {
                val secs = (now - windowStart) / 1000.0
                listener.onStats(sent / secs, bytes * 8 / 1000.0 / secs, dropped)
                sent = 0
                bytes = 0
                windowStart = now
            }
        }
    }

    /** Stop sending first, then the camera, the encoder and the threads. */
    fun stop() {
        val wasRunning = running
        running = false
        if (wasRunning) Native.cameraStop(handle)
        runCatching { session?.close() }
        runCatching { camera?.close() }
        session = null
        camera = null
        output?.join(500)
        output = null
        encoder?.let { codec ->
            runCatching { codec.stop() }
            codec.release()
        }
        encoder = null
        encoderSurface?.release()
        previewSurface?.release()
        encoderSurface = null
        previewSurface = null
        thread.quitSafely()
    }

    private fun createEncoder(size: Size, fps: Int): MediaCodec? {
        for (info in encoderCandidates()) {
            var codec: MediaCodec? = null
            try {
                codec = MediaCodec.createByCodecName(info.name)
                val caps = info.getCapabilitiesForType(MIME)
                val format = MediaFormat.createVideoFormat(MIME, size.width, size.height).apply {
                    setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                    setInteger(MediaFormat.KEY_BIT_RATE, BITRATE)
                    setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                    // The host never asks for a keyframe: one every second.
                    setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
                    setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1)
                    setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                    val modes = caps.encoderCapabilities
                    when {
                        modes?.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR) == true ->
                            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                        modes?.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR) == true ->
                            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
                    }
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                        caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                    ) {
                        setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    }
                }
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                Log.i(TAG, "encoder ${info.name} (hardware=${info.isHardwareAccelerated})")
                return codec
            } catch (e: Exception) {
                Log.w(TAG, "encoder ${info.name} failed, trying the next one", e)
                codec?.release()
            }
        }
        return null
    }

    companion object {
        const val MIME = MediaFormat.MIMETYPE_VIDEO_AVC
        const val BITRATE = 3_000_000

        fun encoderCandidates(): List<MediaCodecInfo> =
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
                .filter { it.isEncoder && it.supportedTypes.any { type -> type.equals(MIME, ignoreCase = true) } }
                .sortedWith(compareByDescending<MediaCodecInfo> { it.isHardwareAccelerated }.thenBy { it.isSoftwareOnly })

        /** The exact size if offered, else the closest in area among 16:9-ish sizes (or any). */
        fun chooseSize(sizes: List<Size>, width: Int, height: Int): Size? {
            sizes.firstOrNull { it.width == width && it.height == height }?.let { return it }
            val target = width.toLong() * height
            val wide = sizes.filter { abs(it.width * 9 - it.height * 16) <= it.height }.ifEmpty { sizes }
            return wide.minByOrNull { abs(it.width.toLong() * it.height - target) }
        }

        /** A fixed [fps] range if there is one, else the range reaching [fps] with the highest floor. */
        fun chooseFps(ranges: List<Range<Int>>, fps: Int): Range<Int>? =
            ranges.firstOrNull { it.lower == fps && it.upper == fps }
                ?: ranges.filter { it.upper == fps }.maxByOrNull { it.lower }
                ?: ranges.filter { it.upper <= fps }.maxByOrNull { it.upper }
                ?: ranges.minByOrNull { it.upper }
    }
}
