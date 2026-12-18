# VisionLink · MaixCam USB / Wi-Fi
from maix import camera, app

cam = camera.Camera(320, 240)
print("MaixCam 320x240")
while not app.need_exit():
    img = cam.read()
    lite_preview(img)
