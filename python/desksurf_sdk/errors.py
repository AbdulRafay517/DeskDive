class SdkError(Exception):
    def __init__(
        self,
        kind: str,  # "connection" or "api"
        message: str,
        *,
        code: str | None = None,
        status: int | None = None,
        details: str = "",  # JSON, or empty
        origin: str = "SdkError",  # the name of the SDK's own exception, for the log
    ) -> None:
        super().__init__(message)
        self.kind = kind
        self.message = message
        self.code = code
        self.status = status
        self.details = details
        self.origin = origin
