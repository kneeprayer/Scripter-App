import Foundation
import Vision
import CoreGraphics

private struct OcrLineOut: Encodable {
    let text: String
    let x: Double
    let y: Double
    let w: Double
    let h: Double
}

private struct OcrResponseOut: Encodable {
    let ok: Bool
    let lines: [OcrLineOut]
    let error: String?
}

private struct ScoredResult {
    let lines: [OcrLineOut]
    let avgConf: Float
    let totalChars: Int
    let hangulCount: Int
    let kanaCount: Int
}

private func countScripts(_ text: String) -> (hangul: Int, kana: Int) {
    var hangul = 0
    var kana = 0
    for scalar in text.unicodeScalars {
        let v = scalar.value
        if (0xAC00...0xD7A3).contains(v) || (0x1100...0x11FF).contains(v) || (0x3130...0x318F).contains(v) {
            hangul += 1
        } else if (0x3040...0x309F).contains(v) || (0x30A0...0x30FF).contains(v) {
            kana += 1
        }
    }
    return (hangul, kana)
}

/// Top-to-bottom rows, left-to-right inside a row. Rows are grouped explicitly because a
/// "nearly equal y" sort predicate is not transitive and yields an unspecified order.
private func readingOrder(_ lines: [OcrLineOut]) -> [OcrLineOut] {
    var rows: [[OcrLineOut]] = []
    for line in lines.sorted(by: { $0.y < $1.y }) {
        if let rowY = rows.last?.first?.y, line.y - rowY <= 0.015 {
            rows[rows.count - 1].append(line)
        } else {
            rows.append([line])
        }
    }
    return rows.flatMap { $0.sorted { $0.x < $1.x } }
}

/// Text read from one tile, in pixels of the whole image with a top-left origin.
private struct Piece {
    var text: String
    var rect: CGRect
    var conf: Float
    var lastTile: Int
    /// The tile border cut through a word on that side, so joining must not insert a space.
    let cutLeft: Bool
    var cutRight: Bool
}

/// Pixels a tile reads beyond the strip it owns, so words on the border are seen whole.
private let tileOverlap: CGFloat = 160

@available(macOS 15.0, *)
private func recognizeTile(
    img: CGImage, index: Int, tile: CGRect, owned: ClosedRange<CGFloat>, lang: String
) async throws -> [Piece] {
    guard let crop = img.cropping(to: tile) else { return [] }
    var req = RecognizeTextRequest()
    req.recognitionLevel = .accurate
    req.usesLanguageCorrection = true
    req.automaticallyDetectsLanguage = false
    req.minimumTextHeightFraction = 0
    req.recognitionLanguages = [Locale.Language(identifier: lang)]
    let observations: [RecognizedTextObservation]
    do {
        observations = try await req.perform(on: crop)
    } catch where lang == "en-US" {
        // Some systems fail to load the accurate English model; the fast one misses small text.
        req.recognitionLevel = .fast
        observations = try await req.perform(on: crop)
    }

    var pieces: [Piece] = []
    for obs in observations {
        // Drop low-confidence symbol/border/artifact detections while keeping small crisp UI text
        guard let top = obs.topCandidates(1).first, top.confidence >= 0.28 else { continue }
        // Vision has a bottom-left origin -> flip to top-left
        let toImage = { (b: CGRect) in
            CGRect(x: tile.minX + b.minX * tile.width, y: (1 - b.maxY) * tile.height,
                   width: b.width * tile.width, height: b.height * tile.height)
        }
        let box = toImage(obs.boundingBox.cgRect)
        let text = top.string

        // Keep the characters this tile owns: whole words by their center, very long ones
        // (Japanese has no spaces) character by character.
        var kept: Range<String.Index>?
        var (minX, maxX) = (CGFloat.infinity, -CGFloat.infinity)
        var (cutLeft, cutRight) = (false, false)
        for word in text.split(whereSeparator: \.isWhitespace) {
            let range = word.startIndex..<word.endIndex
            let wordBox = top.boundingBox(for: range).map { toImage($0.boundingBox.cgRect) } ?? box
            let units: [(Range<String.Index>, CGFloat, CGFloat)]
            if wordBox.width <= tileOverlap * 1.5 {
                units = [(range, wordBox.minX, wordBox.maxX)]
            } else {
                let step = wordBox.width / CGFloat(word.count)
                units = word.indices.enumerated().map { n, at in
                    (at..<word.index(after: at), wordBox.minX + CGFloat(n) * step,
                     wordBox.minX + CGFloat(n + 1) * step)
                }
            }
            for (unit, x0, x1) in units where owned.contains((x0 + x1) / 2) {
                if kept == nil { cutLeft = unit.lowerBound != word.startIndex }
                cutRight = unit.upperBound != word.endIndex
                kept = (kept?.lowerBound ?? unit.lowerBound)..<unit.upperBound
                minX = min(minX, x0)
                maxX = max(maxX, x1)
            }
        }
        guard let kept else { continue }
        pieces.append(Piece(
            text: String(text[kept]),
            rect: CGRect(x: minX, y: box.minY, width: maxX - minX, height: box.height),
            conf: top.confidence, lastTile: index, cutLeft: cutLeft, cutRight: cutRight))
    }
    return pieces
}

/// Joins text that continues in the next tile on the same row.
private func joinAcrossTiles(_ tiles: [[Piece]]) -> [Piece] {
    var out: [Piece] = []
    for (index, pieces) in tiles.enumerated() {
        for piece in pieces.sorted(by: { $0.rect.minX < $1.rect.minX }) {
            let left = out.firstIndex { l in
                let h = min(l.rect.height, piece.rect.height)
                let gap = piece.rect.minX - l.rect.maxX
                return l.lastTile == index - 1
                    && abs(l.rect.midY - piece.rect.midY) < 0.5 * h
                    && max(l.rect.height, piece.rect.height) < 1.6 * h
                    && gap > -h && gap < 1.2 * h
            }
            guard let left else {
                out.append(piece)
                continue
            }
            let glue = out[left].cutRight || piece.cutLeft ? "" : " "
            out[left].text += glue + piece.text
            out[left].rect = out[left].rect.union(piece.rect)
            out[left].conf = min(out[left].conf, piece.conf)
            out[left].cutRight = piece.cutRight
            out[left].lastTile = index
        }
    }
    return out
}

/// Lines of the whole-image pass win, because joining tiles can lose a character at a border.
/// Tiled lines fill in what that pass missed or only read in part.
private func fillGaps(in whole: [Piece], with tiled: [Piece]) -> [Piece] {
    var result = whole
    for piece in tiled {
        let sameRow = result.indices.filter { i in
            let r = result[i].rect
            return abs(r.midY - piece.rect.midY) < 0.5 * max(r.height, piece.rect.height)
                && r.minX < piece.rect.maxX && r.maxX > piece.rect.minX
        }
        let covered = sameRow.reduce(CGFloat(0)) { sum, i in
            sum + min(result[i].rect.maxX, piece.rect.maxX) - max(result[i].rect.minX, piece.rect.minX)
        }
        if covered >= 0.85 * piece.rect.width { continue }
        // Replace fragments of this line, but never drop text that reaches beyond it.
        let slack = piece.rect.height
        let fragments = sameRow.filter {
            result[$0].rect.minX > piece.rect.minX - slack && result[$0].rect.maxX < piece.rect.maxX + slack
        }
        if fragments.count < sameRow.count { continue }
        for i in fragments.reversed() { result.remove(at: i) }
        result.append(piece)
    }
    return result
}

/// Widest strip read at once. Vision shrinks a wide image before it looks for text and then misses
/// small or faint text entirely, so wide regions are also read in side-by-side tiles.
private let maxTileWidth: CGFloat = 900

@available(macOS 15.0, *)
private func performModernVision(
    img: CGImage, lang: String
) async throws -> ScoredResult {
    let (w, h) = (CGFloat(img.width), CGFloat(img.height))
    let count = max(1, Int((w / maxTileWidth).rounded(.up)))
    let step = w / CGFloat(count)

    let everything = -CGFloat.infinity...CGFloat.infinity
    async let whole = recognizeTile(
        img: img, index: 0, tile: CGRect(x: 0, y: 0, width: w, height: h), owned: everything, lang: lang)

    let tiles: [[Piece]] = try await withThrowingTaskGroup(of: (Int, [Piece]).self) { group in
        // A narrow image is fully covered by the whole-image pass
        for i in 0..<count where count > 1 {
            let (lo, hi) = (CGFloat(i) * step, CGFloat(i + 1) * step)
            let x0 = max(0, lo - tileOverlap).rounded(.down)
            let x1 = min(w, hi + tileOverlap).rounded(.up)
            let owned = (i == 0 ? -CGFloat.infinity : lo)...(i == count - 1 ? CGFloat.infinity : hi.nextDown)
            group.addTask {
                (i, try await recognizeTile(
                    img: img, index: i, tile: CGRect(x: x0, y: 0, width: x1 - x0, height: h),
                    owned: owned, lang: lang))
            }
        }
        var tiles = [[Piece]](repeating: [], count: count)
        for try await (i, pieces) in group { tiles[i] = pieces }
        return tiles
    }

    let pieces = fillGaps(in: try await whole, with: joinAcrossTiles(tiles))
    let lines = readingOrder(pieces.map {
        OcrLineOut(text: $0.text, x: $0.rect.minX / w, y: min(max($0.rect.minY / h, 0), 1),
                   w: $0.rect.width / w, h: $0.rect.height / h)
    })
    let scripts = lines.map { countScripts($0.text) }
    return ScoredResult(
        lines: lines,
        avgConf: pieces.isEmpty ? 0 : pieces.map(\.conf).reduce(0, +) / Float(pieces.count),
        totalChars: lines.map(\.text.count).reduce(0, +),
        hangulCount: scripts.map(\.hangul).reduce(0, +),
        kanaCount: scripts.map(\.kana).reduce(0, +)
    )
}

private func encodeJson(_ resp: OcrResponseOut) -> UnsafeMutablePointer<CChar>? {
    guard let data = try? JSONEncoder().encode(resp),
          let str = String(data: data, encoding: .utf8) else {
        return nil
    }
    return strdup(str)
}

@_cdecl("scripter_vision_free_str")
public func scripter_vision_free_str(_ ptr: UnsafeMutablePointer<CChar>?) {
    if let p = ptr {
        free(p)
    }
}

/// Runs Apple Vision OCR on a borrowed `CGImage` using macOS 15+ `RecognizeTextRequest`.
/// Avoids macOS 27.3's legacy `VNRecognizeTextRequest` / Latin-only E5RT Code 13 bug:
/// - `"en"`  -> `.accurate` `en-US` (~65ms)
/// - `"ko"`  -> `.accurate` `ko-KR` (~73ms, Korean + English)
/// - `"ja"`  -> `.accurate` `ja-JP` (~78ms, Japanese + English)
/// - `"auto"` -> runs `ko-KR` & `ja-JP` accurate models (both also read English) and selects best script/confidence.
@_cdecl("scripter_vision_ocr_cgimage")
public func scripter_vision_ocr_cgimage(
    _ imgPtr: UnsafeRawPointer,
    _ langPtr: UnsafePointer<CChar>
) -> UnsafeMutablePointer<CChar>? {
    let img = Unmanaged<CGImage>.fromOpaque(imgPtr).takeUnretainedValue()
    let lang = String(cString: langPtr)

    guard #available(macOS 15.0, *) else {
        return encodeJson(OcrResponseOut(ok: false, lines: [], error: "macOS 15.0 이상이 필요합니다"))
    }

    let sem = DispatchSemaphore(value: 0)
    var response = OcrResponseOut(ok: false, lines: [], error: "OCR 실행 실패")

    Task.detached(priority: .userInitiated) {
        do {
            switch lang {
            case "en":
                let res = try await performModernVision(img: img, lang: "en-US")
                response = OcrResponseOut(ok: true, lines: res.lines, error: nil)
            case "ko":
                let res = try await performModernVision(img: img, lang: "ko-KR")
                response = OcrResponseOut(ok: true, lines: res.lines, error: nil)
            case "ja":
                let res = try await performModernVision(img: img, lang: "ja-JP")
                response = OcrResponseOut(ok: true, lines: res.lines, error: nil)
            default:
                // Auto mode: run ko-KR and ja-JP accurate recognizers (both read English/ASCII cleanly
                // without hitting macOS 27.3's broken standalone en-US E5RT model)
                async let ko = performModernVision(img: img, lang: "ko-KR")
                async let ja = performModernVision(img: img, lang: "ja-JP")
                let (koRes, jaRes) = try await (ko, ja)

                let chosen: ScoredResult
                if jaRes.kanaCount > koRes.hangulCount && jaRes.kanaCount >= 2 {
                    chosen = jaRes
                } else if koRes.hangulCount > jaRes.kanaCount && koRes.hangulCount >= 2 {
                    chosen = koRes
                } else if koRes.lines.isEmpty && !jaRes.lines.isEmpty {
                    chosen = jaRes
                } else if jaRes.lines.isEmpty && !koRes.lines.isEmpty {
                    chosen = koRes
                } else {
                    let koScore = koRes.avgConf * Float(max(koRes.totalChars, 1))
                    let jaScore = jaRes.avgConf * Float(max(jaRes.totalChars, 1))
                    chosen = jaScore > koScore * 1.08 ? jaRes : koRes
                }
                response = OcrResponseOut(ok: true, lines: chosen.lines, error: nil)
            }
        } catch {
            response = OcrResponseOut(ok: false, lines: [], error: "Apple Vision OCR 실패: \(error.localizedDescription)")
        }
        sem.signal()
    }

    sem.wait()
    return encodeJson(response)
}
