'''Draw the twelve local AlvenXOS SVGs as vectors with selectable CJK text.

The input set uses explicit, untransformed shapes and single-line text. Fail on
unsupported geometry instead of silently dropping an object from the report.
'''
import re
from xml.etree import ElementTree as ET

from reportlab.lib.colors import HexColor
from reportlab.pdfbase import pdfmetrics


def _color(value):
    if re.fullmatch(r"#[0-9a-fA-F]{3}", value):
        value = "#" + "".join(c * 2 for c in value[1:])
    return HexColor(value)


def _path(canvas, data):
    '''Only the absolute move/line, horizontal and vertical commands in 01 and 12.'''
    parts = re.findall(r"[MLHV]|-?\d+(?:\.\d+)?", data)
    if "".join(parts) != re.sub(r"[\s,]", "", data):
        raise ValueError(f"Unsupported path: {data}")
    tokens = iter(parts)
    path = canvas.beginPath()
    x = y = 0
    for op in tokens:
        if op in ("M", "L"):
            x, y = float(next(tokens)), float(next(tokens))
        elif op == "H":
            x = float(next(tokens))
        elif op == "V":
            y = float(next(tokens))
        else:
            raise ValueError(f"Missing command in {data}")
        (path.moveTo if op == "M" else path.lineTo)(x, y)
    return path


def draw_figure(canvas, source, left, top, width, page_height):
    '''Fit the ink between SVG x=48 and x=1392 to the report's text column.'''
    root = ET.parse(source).getroot()
    if root.get("viewBox") != "0 0 1440 810":
        raise ValueError(f"Unexpected dimensions: {source}")
    scale = width / (1392 - 48)
    canvas.saveState()
    canvas.translate(left - 48 * scale, page_height - top)
    canvas.scale(scale, -scale)
    for node in root.iter():
        tag = node.tag.split("}")[-1]
        if any(key in node.attrib for key in ("transform", "style", "class")):
            raise ValueError(f"Unsupported presentation attribute in {source}")
        if tag in ("svg", "title", "desc", "g"):
            continue
        a = node.attrib
        x, y = float(a.get("x", 0)), float(a.get("y", 0))
        canvas.saveState()
        fill = a.get("fill", "none") != "none"
        stroke = a.get("stroke", "none") != "none"
        if fill:
            canvas.setFillColor(_color(a["fill"]))
        if stroke:
            canvas.setStrokeColor(_color(a["stroke"]))
            canvas.setLineWidth(float(a.get("stroke-width", 1)))
            if "stroke-dasharray" in a:
                canvas.setDash([float(v) for v in a["stroke-dasharray"].split()])
            if a.get("stroke-linejoin") == "round":
                canvas.setLineJoin(1)
        paint = {"fill": int(fill), "stroke": int(stroke)}
        if tag == "text":
            face = "CB" if a.get("font-weight") == "700" else "CN"
            text = node.text or ""
            if list(node) or not text:
                raise ValueError(f"Expected a single line of text in {source}")
            missing = {ch for ch in text if ord(ch) not in pdfmetrics.getFont(face).face.charWidths}
            if missing:
                raise ValueError(f"Missing glyphs in {source}: {missing}")
            canvas.translate(x, y)
            canvas.scale(1, -1)
            canvas.setFont(face, float(a["font-size"]))
            draw = {"middle": canvas.drawCentredString, "end": canvas.drawRightString,
                    "start": canvas.drawString}[a.get("text-anchor", "start")]
            draw(0, 0, text)
        elif tag == "rect":
            canvas.roundRect(x, y, float(a["width"]), float(a["height"]),
                             float(a.get("rx", 0)), **paint)
        elif tag == "circle":
            canvas.circle(float(a["cx"]), float(a["cy"]), float(a["r"]), **paint)
        elif tag == "line":
            canvas.line(*(float(a[key]) for key in ("x1", "y1", "x2", "y2")))
        elif tag in ("polygon", "polyline"):
            path = canvas.beginPath()
            for i, pair in enumerate(a["points"].split()):
                (path.lineTo if i else path.moveTo)(*map(float, pair.split(",")))
            if tag == "polygon":
                path.close()
            canvas.drawPath(path, **paint)
        elif tag == "path":
            canvas.drawPath(_path(canvas, a["d"]), **paint)
        else:
            raise ValueError(f"Unsupported SVG element {tag} in {source}")
        canvas.restoreState()
    canvas.restoreState()
