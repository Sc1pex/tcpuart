set(srcs "main.c" "tcp.c" "uart.c")

if(CONFIG_ESP_NET_QEMU)
    list(APPEND srcs "net_qemu.c")
else()
    list(APPEND srcs "wifi.c")
endif()

if(CONFIG_ESP_STATUS_LED_ENABLED)
    list(APPEND srcs "status.c")
endif()

idf_component_register(SRCS ${srcs}
                    INCLUDE_DIRS ".")
