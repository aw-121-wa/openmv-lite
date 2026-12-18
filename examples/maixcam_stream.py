"""Run on MaixCam in MaixVision. Use only on a trusted network."""
from maix import app, camera, http

cam = camera.Camera(320, 240)
stream = http.JpegStreamer(port=8000)
stream.start()
try:
    print("VisionLink: http://{}:{}/stream".format(stream.host(), stream.port()))
    while not app.need_exit():
        img = cam.read()
        stream.write(img)
finally:
    stream.stop()
