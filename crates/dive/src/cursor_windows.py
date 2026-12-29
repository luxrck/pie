"""Local, click-through feedback. Never move the user's system pointer."""


class _DiveCursor:
    def __init__(self):
        import queue
        self.events = queue.SimpleQueue()
        self.worker = None
        self.position = None
        self.shape = None

    def start(self):
        import ctypes as c
        from ctypes import wintypes as wt
        point = wt.POINT()
        if c.windll.user32.GetPhysicalCursorPos(c.byref(point)):
            self.position = (point.x, point.y)
            self._show("arrow")

    @staticmethod
    def _shape(frame, position):
        if frame.scene:
            key = _hit(frame.scene.stack, position)
            frame = frame.scene.frames.get(key)
        if frame:
            x, y = position
            for box, role in reversed(frame.cursor_regions):
                if (box["x"] <= x < box["x"] + box["width"]
                        and box["y"] <= y < box["y"] + box["height"]):
                    if role == "UIALink":
                        return "hand"
                    if role == "UIAButton":
                        return "arrow"
                    if role == "UIAProgressBar":
                        return "busy"
                    return "text"
        return "arrow"

    def observe(self, frame):
        if self.position is None:
            return
        shape = self._shape(frame, self.position)
        if shape != self.shape:
            self._show(shape)

    def post(self, frame, action):
        kind = action["action"]
        if kind not in _POINTER:
            return
        point = _native.map_pointer(frame.image, action)
        suffix = "2" if kind == "drag" else ""
        self.position = point["x" + suffix], point["y" + suffix]
        self._show(self._shape(frame, self.position), kind)

    def _show(self, shape, kind=None):
        self.shape = shape
        if self.worker is None or not self.worker.is_alive():
            self.worker = _threading.Thread(target=self._run, daemon=True)
            self.worker.start()
        if self.worker.is_alive():
            ready = _threading.Event() if kind == "move" else None
            self.events.put((*self.position, shape, kind == "click", ready))
            if ready:
                ready.wait(.16)

    def _run(self):
        import ctypes as c
        from ctypes import wintypes as wt
        import queue

        u, g = c.WinDLL("user32"), c.WinDLL("gdi32")
        # Match pie-cu's physical desktop coordinates on mixed-DPI monitors.
        u.SetThreadDpiAwarenessContext(c.c_void_p(-4))
        u.CreateWindowExW.restype = g.CreateCompatibleDC.restype = c.c_void_p
        g.CreateDIBSection.restype = g.SelectObject.restype = c.c_void_p
        # WS_EX_LAYERED | TRANSPARENT | NOACTIVATE | TOOLWINDOW, WS_POPUP
        size, tip = 40, 18
        hwnd = c.c_void_p(u.CreateWindowExW(0x080800A0, "STATIC", "Pie Dive cursor",
                                           0x80000000, 0, 0, size, size, None, None, None, None))
        if not hwnd:
            return
        dc = c.c_void_p(g.CreateCompatibleDC(None))
        bitmap = old = None
        try:
            if not dc or not u.SetWindowDisplayAffinity(hwnd, 0x11):
                return
            # Top-down 32-bit DIB. The compositor retains the last frame even
            # when the window is repainted or the agent is waiting for a model.
            header = (c.c_int32 * 10)(40, size, -size, (32 << 16) | 1)
            bits = c.c_void_p()
            bitmap = c.c_void_p(g.CreateDIBSection(dc, header, 0, c.byref(bits), None, 0))
            if not bitmap:
                return
            old = c.c_void_p(g.SelectObject(dc, bitmap))
            blend = (c.c_ubyte * 4)(0, 0, 255, 1)  # AC_SRC_ALPHA
            origin, extent = wt.POINT(), wt.SIZE(size, size)
            frames = {}
            msg = wt.MSG()
            pulse = 0
            dest = None
            while True:
                while u.PeekMessageW(c.byref(msg), None, 0, 0, 1):
                    u.DispatchMessageW(c.byref(msg))
                try:
                    x, y, shape, click, ready = self.events.get(timeout=.025 if pulse else .2)
                    end = wt.POINT(x - tip, y - tip)
                    # Animate only the local overlay. Never send intermediate
                    # mouse events to controls crossed on the way to the target.
                    if dest and ready and abs(end.x - dest.x) + abs(end.y - dest.y) > 24:
                        from time import sleep
                        for t in (.1, .35, .65, .9):
                            u.SetWindowPos(hwnd, None, round(dest.x + t * (end.x - dest.x)),
                                           round(dest.y + t * (end.y - dest.y)), 0, 0, 0x15)
                            sleep(.012)
                    dest = end
                    pulse = _now() + .4 if click else 0
                except queue.Empty:
                    if not pulse:
                        continue
                step = max(0, round((pulse - _now()) * 40))
                if not step:
                    pulse = 0
                if (shape, step) not in frames:
                    frames[shape, step] = self._pixels(size, tip, step, shape)
                c.memmove(bits, frames[shape, step], size * size * 4)
                if not u.UpdateLayeredWindow(hwnd, None, c.byref(dest), c.byref(extent),
                                             dc, c.byref(origin), 0, c.byref(blend), 2):
                    return
                # HWND_TOPMOST, NOSIZE | NOMOVE | NOACTIVATE | SHOWWINDOW
                u.SetWindowPos(hwnd, c.c_void_p(-1), 0, 0, 0, 0, 0x53)
                if ready:
                    ready.set()
                    ready = None
        finally:
            if old:
                g.SelectObject(dc, old)
            if bitmap:
                g.DeleteObject(bitmap)
            if dc:
                g.DeleteDC(dc)
            u.DestroyWindow(hwnd)

    @staticmethod
    def _pixels(size, tip, step, shape):
        """Premultiplied BGRA. All shapes share the same physical hotspot."""
        from math import exp, hypot, sqrt

        def coverage(d):
            return min(1, max(0, .5 - d))

        pixels = bytearray()
        # Distance to the convex hull of the tip and a circle at (9, 9).
        sine = 6 / hypot(9, 9)
        cosine = sqrt(1 - sine * sine)
        for y in range(-tip, size - tip):
            for x in range(-tip, size - tip):
                along, across = (x + y) / sqrt(2), abs(x - y) / sqrt(2)
                edge = along * cosine + across * sine
                if shape == "text":
                    # I-beam with rounded serifs, centered on the insertion point.
                    d = min(max(abs(x), abs(y) - 8) - .95,
                            hypot(max(0, abs(x) - 3), abs(y) - 8) - 1)
                elif shape == "hand":
                    # Extended index finger, curled fingers, palm and thumb.
                    d = min(hypot(x, y - min(11, max(1, y))) - 1.65,
                            hypot(max(0, abs(x - 4) - 3), max(0, abs(y - 12) - 2)) - 3,
                            hypot(x + 4 - min(4, max(0, y - 9)), max(0, 9 - y, y - 13)) - 1.6,
                            *(hypot(x - i, max(0, top - y, y - 12)) - 1.55
                              for i, top in ((3, 6), (6, 7), (9, 8))))
                elif shape == "busy":
                    d = abs(hypot(x, y) - 6) - 1.5
                elif edge <= 0:
                    d = hypot(x, y)
                elif edge < hypot(9, 9) * cosine:
                    d = across * cosine - along * sine
                else:
                    d = hypot(x - 9, y - 9) - 6
                fill = coverage(d)
                rim = coverage(d - 1.1) - fill
                clear = 1 - fill - rim
                shadow = .22 * exp(-max(0, d - 1)**2 / 7)
                wave = (step / 22) * coverage(abs(hypot(x, y) - (16 - .75 * step)) - .8)
                alpha = fill + rim + clear * (wave + (1 - wave) * shadow)
                glow = exp(-((x - 7)**2 + (y - 6)**2) / 13)
                color = (45 + 65 * glow, 85 + 65 * glow, 246 + 9 * glow)
                for channel, ink in zip(color, (45, 95, 250)):
                    pixels.append(round(fill * channel + rim * 255 + clear * wave * ink))
                pixels.append(round(alpha * 255))
        return bytes(pixels)


if _native.status().get("platform") == "windows":
    _dive.cursor = _DiveCursor()
