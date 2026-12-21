from wardrobe_client import WardrobeClient

from ._native import WardrobeEmbeddedEngine


class WardrobeEmbedded(WardrobeClient):
    def __init__(self, engine, access_mode="read_write"):
        super().__init__(None, access_mode=access_mode)
        self._engine = engine

    @classmethod
    def open(cls, target, *, access_mode="read_write"):
        return cls(WardrobeEmbeddedEngine.open(target, access_mode), access_mode)
