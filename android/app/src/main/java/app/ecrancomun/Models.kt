package app.ecrancomun

import org.json.JSONArray
import org.json.JSONObject

data class HostEntry(val name: String, val addr: String, val fingerprint: String, val lastDisplay: Int?) {
    companion object {
        fun parse(o: JSONObject) = HostEntry(
            name = o.optString("name"),
            addr = o.optString("addr"),
            fingerprint = o.getString("fingerprint"),
            lastDisplay = if (o.isNull("last_display")) null else o.optInt("last_display"),
        )

        fun parseList(json: String): List<HostEntry> {
            val array = JSONArray(json)
            return (0 until array.length()).map { parse(array.getJSONObject(it)) }
        }
    }
}

data class DisplayInfo(
    val id: Int,
    val name: String,
    val width: Int,
    val height: Int,
    val refreshHz: Int,
    val isVirtual: Boolean,
) {
    companion object {
        fun parse(o: JSONObject) = DisplayInfo(
            id = o.getInt("id"),
            name = o.optString("name"),
            width = o.optInt("width"),
            height = o.optInt("height"),
            refreshHz = o.optInt("refresh_hz"),
            isVirtual = o.optBoolean("is_virtual"),
        )

        fun parseList(array: JSONArray): List<DisplayInfo> =
            (0 until array.length()).map { parse(array.getJSONObject(it)) }

        fun parseList(json: String): List<DisplayInfo> = parseList(JSONArray(json))
    }
}
